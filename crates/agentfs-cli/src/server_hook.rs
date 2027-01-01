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
//! - `pre-auto-gc`: the clean-up after a push, in git's place
//!   (`server_clean_up`).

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
