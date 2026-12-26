//! `agentfs server-hook`: the chart's git server's hooks (docs/csi.md).
//!
//! - `pre-receive`: git's `receive-pack` runs it in a volume's repository
//!   with the push's updates on its standard input and nginx's
//!   `REMOTE_USER` in its environment; it hands both to
//!   `agentfs_service::server_pre_receive` and refuses the whole push (exit
//!   1, the reason on its standard error, which git relays) when the
//!   service does. The judges are the domains', reached only through the
//!   service.
//! - `post-receive`: run once git has moved the refs, it sends the admin
//!   service one notice naming the repository (`POST /admin/v1/notify` on
//!   its Unix socket), which answers the ref watches held on it
//!   (docs/remotes.md, "Ref watch"). The watch is level-triggered, so a
//!   notice that fails delays a watch's answer by one wait at most: it is
//!   logged and the push stands.
//! - `reference-transaction`: git runs it for each step of a change of refs.
//!   Before the refs move, all they will name is made to survive a power
//!   cut; when it cannot be, nothing moves.
//! - `receive-report`: run once the refs have moved, it writes the report the
//!   client gets, and only once those moves survive a power cut too. When
//!   they do not, git reports every ref as failed, and the client keeps what
//!   it holds (docs/csi.md, "The git server").
//! - `pre-auto-gc`: git asks it before each clean-up after a push. It
//!   removes what an earlier clean-up left unfinished and refuses one the
//!   disk has no room for: a merge that fills the disk would fail every
//!   volume's pushes (docs/runbooks/home-server.md, "The server's disk").

use std::io::{Read as _, Write as _};
use std::path::Path;
use std::process::ExitCode;
use std::time::Duration;

use agentfs_os::durable::Durable;
use anyhow::Context as _;

/// The hook, run by `git receive-pack` in the repository `git_dir`: exit 0
/// admits the push, 1 refuses it whole.
pub(crate) fn pre_receive(git_dir: &Path) -> anyhow::Result<ExitCode> {
    let mut input = String::new();
    std::io::stdin()
        .read_to_string(&mut input)
        .context("reading the hook's input")?;
    let user = std::env::var("REMOTE_USER").ok();
    Ok(
        match agentfs_service::server_pre_receive(git_dir, user.as_deref(), &input) {
            Ok(()) => ExitCode::SUCCESS,
            Err(why) => {
                eprintln!("agentfs: push refused: {why}");
                ExitCode::FAILURE
            }
        },
    )
}

/// Where the chart's git server's admin service listens, in its
/// `git-server` container.
pub(crate) const ADMIN_SOCKET: &str = "/run/git-server/admin/admin.sock";

/// The admin service's notice path (`agentfs_csi::server_watch`).
const NOTIFY_PATH: &str = "/admin/v1/notify";

/// How long the notice may take.
const NOTICE_TIMEOUT: Duration = Duration::from_secs(5);

/// The hook, run by `git receive-pack` in the repository `git_dir` once its
/// refs moved: one notice on `socket` naming the repository
/// (`<install>/<id>.git`, its last two path names). No socket, no notice.
/// Always exit 0.
pub(crate) fn post_receive(git_dir: &Path, socket: &Path) -> ExitCode {
    // git writes the updates to the hook's input; read them so it never
    // writes to a closed pipe.
    let mut input = Vec::new();
    let _ = std::io::stdin().read_to_end(&mut input);
    if !socket.exists() {
        return ExitCode::SUCCESS;
    }
    if let Err(e) = notify(git_dir, socket) {
        eprintln!("agentfs: the ref watch notice was not sent: {e}");
    }
    ExitCode::SUCCESS
}

fn notify(git_dir: &Path, socket: &Path) -> anyhow::Result<()> {
    let dir = git_dir
        .canonicalize()
        .with_context(|| format!("reading {}", git_dir.display()))?;
    let name = |p: Option<&Path>| {
        p.and_then(Path::file_name)
            .and_then(|n| n.to_str())
            .map(str::to_owned)
    };
    let (Some(install), Some(repo)) = (name(dir.parent()), name(Some(&dir))) else {
        anyhow::bail!("{} is no <install>/<id>.git", dir.display());
    };
    let body = format!("{install}/{repo}");
    let mut stream = std::os::unix::net::UnixStream::connect(socket)
        .with_context(|| format!("connecting to {}", socket.display()))?;
    stream.set_read_timeout(Some(NOTICE_TIMEOUT))?;
    stream.set_write_timeout(Some(NOTICE_TIMEOUT))?;
    write!(
        stream,
        "POST {NOTIFY_PATH} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\
         Content-Type: text/plain\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    )?;
    let mut answer = String::new();
    stream.read_to_string(&mut answer)?;
    let status = answer.split_whitespace().nth(1).unwrap_or_default();
    if status != "204" {
        anyhow::bail!("the admin service answered {status:?} for {body}");
    }
    Ok(())
}

/// The hook, run by git in the repository `git_dir` at `state` of a change
/// of refs: exit 1 at `prepared` lets no ref move.
pub(crate) fn reference_transaction(git_dir: &Path, state: &str, durable: &Durable) -> ExitCode {
    // git writes the updates to the hook's input; read them so it never
    // writes to a closed pipe.
    let _ = std::io::copy(&mut std::io::stdin(), &mut std::io::sink());
    if state != "prepared" {
        return ExitCode::SUCCESS;
    }
    synced(git_dir, durable)
}

/// The hook, run by `git receive-pack` in the repository `git_dir` with its
/// report on standard input; what it writes is what the client reads.
pub(crate) fn receive_report(git_dir: &Path, durable: &Durable) -> anyhow::Result<ExitCode> {
    let mut report = Vec::new();
    std::io::stdin()
        .read_to_end(&mut report)
        .context("reading git's report")?;
    let code = synced(git_dir, durable);
    if code == ExitCode::SUCCESS {
        let mut stdout = std::io::stdout().lock();
        stdout.write_all(&report)?;
        stdout.flush()?;
    }
    Ok(code)
}

fn synced(git_dir: &Path, durable: &Durable) -> ExitCode {
    match durable.sync(git_dir) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("agentfs: git server closed: {e}");
            ExitCode::FAILURE
        }
    }
}

/// The part of the filesystem a clean-up leaves free, for the pushes that
/// land while it runs: one part in this many.
const RESERVE: u64 = 20;

/// The hook, run by `git maintenance run --auto` in the repository
/// `git_dir`, which holds its `maintenance.lock`: exit 0 lets the clean-up
/// run, 1 skips it until the next push asks again. A clean-up git runs after
/// a push has no standard error left, so what it did is appended to `log`
/// too.
pub(crate) fn pre_auto_gc(git_dir: &Path, log: Option<&Path>) -> ExitCode {
    // git names the repository `.`.
    let name = git_dir
        .canonicalize()
        .unwrap_or_else(|_| git_dir.to_owned());
    let say = |line: String| {
        let line = format!("agentfs: {}: {line}\n", name.display());
        eprint!("{line}");
        if let Some(log) = log
            && let Ok(mut file) = std::fs::OpenOptions::new().append(true).open(log)
        {
            let _ = file.write_all(line.as_bytes());
        }
    };
    match sweep(git_dir).and_then(|swept| {
        for name in swept {
            say(format!("removed {name}, left by an interrupted clean-up"));
        }
        room(git_dir)
    }) {
        Ok(Room { needed, free }) if needed <= free => ExitCode::SUCCESS,
        Ok(Room { needed, free }) => {
            say(format!(
                "clean-up skipped: it needs {needed} bytes free and {free} are"
            ));
            ExitCode::FAILURE
        }
        Err(e) => {
            say(format!("clean-up skipped: {e:#}"));
            ExitCode::FAILURE
        }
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

/// The bytes a clean-up needs free, and the bytes that are.
struct Room {
    needed: u64,
    free: u64,
}

/// What git's geometric repack will write at most, the packs it merges and
/// the loose objects, whose copies it removes only once the new pack is
/// whole, with [`RESERVE`] on top.
fn room(git_dir: &Path) -> anyhow::Result<Room> {
    let objects = git_dir.join("objects");
    let mut packs = Vec::new();
    let mut cruft = 0;
    for entry in std::fs::read_dir(objects.join("pack"))? {
        let path = entry?.path();
        if path.extension().is_none_or(|ext| ext != "pack") {
            continue;
        }
        let bytes = path.metadata()?.len();
        // git leaves a pack of unreachable objects out of the progression.
        if path.with_extension("mtimes").exists() {
            cruft += bytes;
        } else {
            let count = object_count(&path.with_extension("idx"))
                .with_context(|| format!("reading the index of {}", path.display()))?;
            packs.push((count, bytes));
        }
    }
    packs.sort_unstable();
    let counts: Vec<u64> = packs.iter().map(|(count, _)| *count).collect();
    let merged = agentfs_git::geometry::roll_up(&counts);
    let mut needed: u64 = packs[..merged].iter().map(|(_, bytes)| bytes).sum();
    if merged == packs.len() {
        needed += cruft;
    }
    for entry in std::fs::read_dir(&objects)? {
        let entry = entry?;
        // The loose objects' directories: `00` to `ff`.
        if entry.file_name().len() == 2 {
            for object in std::fs::read_dir(entry.path())? {
                needed += object?.metadata()?.len();
            }
        }
    }
    let disk = rustix::fs::statvfs(&objects)?;
    Ok(Room {
        needed: needed.saturating_add(disk.f_blocks.saturating_mul(disk.f_frsize) / RESERVE),
        free: disk.f_bavail.saturating_mul(disk.f_frsize),
    })
}

/// How many objects a version 2 pack index holds: the last entry of its
/// fan-out table.
fn object_count(idx: &Path) -> anyhow::Result<u64> {
    let mut head = [0; 8 + 256 * 4];
    std::fs::File::open(idx)?.read_exact(&mut head)?;
    anyhow::ensure!(
        head.starts_with(b"\xfftOc\0\0\0\x02"),
        "{} is no version 2 pack index",
        idx.display()
    );
    let [.., a, b, c, d] = head;
    Ok(u32::from_be_bytes([a, b, c, d]).into())
}
