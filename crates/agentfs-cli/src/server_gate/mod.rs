//! `agentfs server-gate`: what stands between the chart's git server's
//! repositories and every git request (docs/csi.md, "The git server").
//!
//! - [`front`]: the CGI program nginx runs instead of `git http-backend`. It
//!   answers nothing about a ref before that ref is on disk, and nothing at
//!   all from a repository not yet found whole.
//! - [`check`]: the check that finds a repository whole, at every start of
//!   the server and by hand after a repair.
//!
//! Which repositories are open is kept outside the claim, in a directory
//! that every start of the server's container begins empty: a check says
//! what the disk held, and a server that was killed is a new question.

pub(crate) mod check;
pub(crate) mod front;

use std::io;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use agentfs_contracts::identity::ServerPath;
use agentfs_os::durable::Durable;

use crate::{ServerDirs, ServerGateCommand};

/// The server's directories in its image and the chart's pod.
pub(crate) const REPOS: &str = "/srv/git/repos";
/// Emptied by the entrypoint at each start of the container.
pub(crate) const STATE: &str = "/run/git-server/gate";
/// Where the image's git keeps its CGI program.
pub(crate) const BACKEND: &str = "/usr/lib/git-core/git-http-backend";

/// Runs one command of the gate.
pub(crate) fn run(command: ServerGateCommand) -> anyhow::Result<ExitCode> {
    let server = |dirs: ServerDirs| Server {
        repos: dirs.repos,
        state: dirs.gate,
        durable: Durable::at(dirs.shared),
    };
    let git = || {
        agentfs_git::git_cli::find_git()
            .ok_or_else(|| anyhow::anyhow!("no git in {}", agentfs_git::git_cli::GIT_PATH))
    };
    match command {
        ServerGateCommand::Front { dirs, backend } => Ok(front::run(&server(dirs), &backend)),
        ServerGateCommand::OpenAll { dirs } => {
            check::open_all(&server(dirs), &git()?)?;
            Ok(ExitCode::SUCCESS)
        }
        ServerGateCommand::Check { repository, dirs } => {
            let name = self::repository(&repository)
                .ok_or_else(|| anyhow::anyhow!("{repository} is not <install>/<id>"))?;
            Ok(ExitCode::from(check::by_hand(
                &server(dirs),
                &git()?,
                &name,
            )?))
        }
    }
}

/// The server's directories.
#[derive(Debug, Clone)]
pub(crate) struct Server {
    /// The repositories, `<install>/<id>.git` each.
    pub repos: PathBuf,
    /// What this start of the container knows: one file per open or closed
    /// repository.
    pub state: PathBuf,
    /// The sync its processes share.
    pub durable: Durable,
}

/// The repository `text` names, with or without its `.git`.
pub(crate) fn repository(text: &str) -> Option<ServerPath> {
    let id = text.strip_suffix(".git").unwrap_or(text);
    ServerPath::parse(&format!("{id}.git")).ok()
}

/// Whether a repository may be served.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Gate {
    Open,
    /// Not served, and why, as its check said; none before its first one
    /// ended.
    Closed(Option<String>),
}

impl Server {
    pub fn repo(&self, name: &ServerPath) -> PathBuf {
        self.repos.join(name.to_string())
    }

    fn state(&self, name: &ServerPath, what: &str) -> PathBuf {
        self.state.join(format!("{name}.{what}"))
    }

    pub fn gate(&self, name: &ServerPath) -> io::Result<Gate> {
        if self.state(name, "open").try_exists()? {
            return Ok(Gate::Open);
        }
        match std::fs::read_to_string(self.state(name, "closed")) {
            Ok(why) => Ok(Gate::Closed(Some(why))),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(Gate::Closed(None)),
            Err(e) => Err(e),
        }
    }

    pub fn open(&self, name: &ServerPath) -> io::Result<()> {
        std::fs::create_dir_all(self.state.join(name.install().as_str()))?;
        std::fs::write(self.state(name, "open"), "")?;
        match std::fs::remove_file(self.state(name, "closed")) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
            _ => Ok(()),
        }
    }

    fn close(&self, name: &ServerPath, why: &str) -> io::Result<()> {
        std::fs::create_dir_all(self.state.join(name.install().as_str()))?;
        std::fs::write(self.state(name, "closed"), why)
    }
}

/// Whether `repo` holds nothing yet: a readable `HEAD`, no object and no
/// reflog. The admin service makes one so, and it needs no check.
pub(crate) fn is_new(repo: &Path) -> io::Result<bool> {
    if !std::fs::read(repo.join("HEAD"))?.starts_with(b"ref: ") || holds_a_file(&repo.join("logs"))?
    {
        return Ok(false);
    }
    for entry in std::fs::read_dir(repo.join("objects"))? {
        let entry = entry?;
        // `info` holds what git derives, never an object.
        if entry.file_name() != "info" && holds_a_file(&entry.path())? {
            return Ok(false);
        }
    }
    Ok(true)
}

/// Whether a file lies anywhere under `dir`, which may be absent.
fn holds_a_file(dir: &Path) -> io::Result<bool> {
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(e),
    };
    for entry in entries {
        let entry = entry?;
        if !entry.file_type()?.is_dir() || holds_a_file(&entry.path())? {
            return Ok(true);
        }
    }
    Ok(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_repository_is_named_with_or_without_git() {
        let id = "home/01010101-0101-4101-8101-010101010101";
        let path = repository(id).unwrap();
        assert_eq!(path.to_string(), format!("{id}.git"));
        assert_eq!(repository(&path.to_string()), Some(path));
        assert_eq!(repository("home/../x"), None);
    }
}
