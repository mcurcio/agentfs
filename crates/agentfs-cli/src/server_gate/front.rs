//! The CGI program in front of `git http-backend` (docs/csi.md, "The git
//! server").
//!
//! A ref on disk is what lets a volume drop its own copy, so a ref that
//! would not outlive a power cut may not be named: not in the report of the
//! push that moved it (the server's hooks sync there), and not in a ref list
//! another client asks for in between. The front holds each ref list until
//! what it names is on disk. Everything else streams: it becomes `git
//! http-backend` itself.

use std::fs::File;
use std::io::{self, Read, Seek as _, Write as _};
use std::os::unix::process::CommandExt as _;
use std::path::Path;
use std::process::{Command, ExitCode, Stdio};

use agentfs_contracts::identity::ServerPath;

use super::{Gate, Server, is_new, repository};

/// The longest `git-upload-pack` request git reads (its
/// `http.maxRequestBuffer`); it refuses a longer one itself.
const MAX_REQUEST: u64 = 10 << 20;

/// How soon a client asks again for a repository not open.
const RETRY_AFTER_SECONDS: u32 = 5;

/// One request, as CGI hands it over.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
struct Request {
    path: String,
    query: String,
    protocol: String,
    encoding: String,
    length: Option<u64>,
}

impl Request {
    fn from_env() -> Self {
        let var = |name| std::env::var(name).unwrap_or_default();
        Self {
            path: var("PATH_INFO"),
            query: var("QUERY_STRING"),
            protocol: var("HTTP_GIT_PROTOCOL"),
            encoding: var("HTTP_CONTENT_ENCODING"),
            length: var("CONTENT_LENGTH").parse().ok(),
        }
    }

    /// The repository, and what is asked of it.
    fn split(&self) -> Option<(ServerPath, &str)> {
        let (repo, rest) = self.path.trim_start_matches('/').split_once(".git/")?;
        Some((repository(repo)?, rest))
    }

    /// Protocol 2: a fetch's ref list is a request of its own, not part of
    /// `info/refs`.
    fn is_v2(&self) -> bool {
        self.protocol.split(':').any(|p| p == "version=2")
    }
}

/// What the front does with a request of an open repository.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Route {
    /// Names no ref.
    PassOn,
    /// Its answer lists refs.
    Hold,
    /// A fetch's request: a list or not, as its first command says.
    ByCommand,
}

fn route(request: &Request, rest: &str) -> Route {
    let fetch = request
        .query
        .split('&')
        .any(|p| p == "service=git-upload-pack");
    match rest {
        "info/refs" if fetch && request.is_v2() => Route::PassOn,
        "info/refs" => Route::Hold,
        // Before protocol 2 a fetch names what it wants by object.
        "git-upload-pack" if request.is_v2() => Route::ByCommand,
        _ => Route::PassOn,
    }
}

/// Whether the `git-upload-pack` request `body` asks for the ref list: its
/// first packet, inflated if the client compressed it.
fn lists_refs(body: &mut dyn Read, encoding: &str) -> bool {
    fn first(body: &mut dyn Read) -> io::Result<Vec<u8>> {
        let mut size = [0; 4];
        body.read_exact(&mut size)?;
        let size = std::str::from_utf8(&size)
            .ok()
            .and_then(|s| usize::from_str_radix(s, 16).ok())
            .and_then(|s| s.checked_sub(4))
            .ok_or(io::ErrorKind::InvalidData)?;
        let mut packet = vec![0; size];
        body.read_exact(&mut packet)?;
        Ok(packet)
    }
    let packet = match encoding {
        "gzip" | "x-gzip" => first(&mut flate2::read::GzDecoder::new(body)),
        _ => first(body),
    };
    // One that cannot be read is git's to refuse.
    packet.is_ok_and(|p| p.trim_ascii_end() == b"command=ls-refs")
}

/// Answers the request in the environment and on standard input, or becomes
/// `backend`, which answers it.
pub(crate) fn run(server: &Server, backend: &Path) -> ExitCode {
    match answer(server, backend, &Request::from_env()) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("agentfs: the git request was not answered: {e:#}");
            ExitCode::FAILURE
        }
    }
}

fn answer(server: &Server, backend: &Path, request: &Request) -> anyhow::Result<()> {
    let Some((name, rest)) = request.split() else {
        // No repository of the server's, so none it checked.
        return answer_with("404 Not Found", "", "no such repository");
    };
    let repo = server.repo(&name);
    if !repo.join("HEAD").try_exists()? {
        return pass_on(backend, None);
    }
    if let Some(why) = server.durable.closed()? {
        eprintln!("agentfs: git server closed: {why}");
        return unavailable(
            "the server's disk lost a write; it is closed until it is started anew",
        );
    }
    if server.gate(&name)? != Gate::Open {
        if is_new(&repo)? {
            server.open(&name)?;
        } else {
            let why = match server.gate(&name)? {
                Gate::Open => None,
                Gate::Closed(None) => Some("the repository is being checked".to_owned()),
                Gate::Closed(Some(why)) => Some(format!("the repository is closed: {why}")),
            };
            if let Some(why) = why {
                return unavailable(&why);
            }
        }
    }
    match route(request, rest) {
        Route::PassOn => pass_on(backend, None),
        Route::Hold => hold(server, &repo, backend, None),
        Route::ByCommand => {
            // Of no stated length, it is read to its end, or to where git
            // refuses it.
            let length = request.length.unwrap_or(MAX_REQUEST + 1);
            if request.length.is_some() && length > MAX_REQUEST {
                return pass_on(backend, None);
            }
            // git reads the request itself, as the client sent it.
            let mut body = File::from(rustix::fs::memfd_create(
                "request",
                rustix::fs::MemfdFlags::CLOEXEC,
            )?);
            io::copy(&mut io::stdin().take(length), &mut body)?;
            body.rewind()?;
            let list = lists_refs(&mut &body, &request.encoding);
            body.rewind()?;
            if list {
                hold(server, &repo, backend, Some(body))
            } else {
                pass_on(backend, Some(body))
            }
        }
    }
}

/// This process becomes `backend`, reading `body` or what this one was to.
fn pass_on(backend: &Path, body: Option<File>) -> anyhow::Result<()> {
    let mut git = Command::new(backend);
    if let Some(body) = body {
        git.stdin(body);
    }
    let e = git.exec();
    Err(anyhow::Error::new(e).context(format!("running {}", backend.display())))
}

/// `backend`'s answer, given once every ref it can have read is on disk.
fn hold(server: &Server, repo: &Path, backend: &Path, body: Option<File>) -> anyhow::Result<()> {
    let out = Command::new(backend)
        .stdin(body.map_or_else(Stdio::inherit, Stdio::from))
        .stderr(Stdio::inherit())
        .output()?;
    if let Err(e) = server.durable.sync(repo) {
        eprintln!("agentfs: git server closed: {e}");
        return unavailable("the server's disk could not be synced");
    }
    let mut stdout = io::stdout().lock();
    stdout.write_all(&out.stdout)?;
    stdout.flush()?;
    Ok(())
}

/// 503, which a volume reads as a home it cannot reach: it keeps what it
/// has and asks again.
fn unavailable(why: &str) -> anyhow::Result<()> {
    answer_with(
        "503 Service Unavailable",
        &format!("Retry-After: {RETRY_AFTER_SECONDS}\r\n"),
        why,
    )
}

fn answer_with(status: &str, header: &str, why: &str) -> anyhow::Result<()> {
    let mut stdout = io::stdout().lock();
    write!(
        stdout,
        "Status: {status}\r\n{header}Content-Type: text/plain\r\nCache-Control: no-cache\r\n\r\n\
         agentfs: {why}\n"
    )?;
    stdout.flush()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const V: &str = "home/01010101-0101-4101-8101-010101010101";

    fn request(path: &str, query: &str, protocol: &str) -> Request {
        Request {
            path: path.to_owned(),
            query: query.to_owned(),
            protocol: protocol.to_owned(),
            ..Request::default()
        }
    }

    #[test]
    fn only_an_answer_that_lists_refs_is_held() {
        let route = |rest: &str, query: &str, protocol: &str| {
            let request = request(&format!("/{V}.git/{rest}"), query, protocol);
            let (name, rest) = request.split().unwrap();
            assert_eq!(name.to_string(), format!("{V}.git"));
            super::route(&request, rest)
        };
        let fetch = "service=git-upload-pack";
        assert_eq!(route("info/refs", fetch, "version=2"), Route::PassOn);
        assert_eq!(route("info/refs", fetch, ""), Route::Hold);
        assert_eq!(route("info/refs", fetch, "version=1"), Route::Hold);
        assert_eq!(
            route("info/refs", "service=git-receive-pack", "version=2"),
            Route::Hold
        );
        // The list of a client that speaks no git protocol.
        assert_eq!(route("info/refs", "", ""), Route::Hold);
        assert_eq!(route("git-upload-pack", "", "version=2"), Route::ByCommand);
        assert_eq!(route("git-upload-pack", "", ""), Route::PassOn);
        assert_eq!(route("git-receive-pack", "", ""), Route::PassOn);
    }

    #[test]
    fn a_ref_list_is_known_by_its_first_command() {
        let list = b"0014command=ls-refs\n0015agent=git/2.98.00001".as_slice();
        assert!(lists_refs(&mut &*list, ""));
        assert!(lists_refs(&mut b"0013command=ls-refs0000".as_slice(), ""));
        assert!(!lists_refs(&mut b"0011command=fetch0001".as_slice(), ""));
        assert!(!lists_refs(&mut b"zzzz".as_slice(), ""));
        assert!(!lists_refs(&mut b"".as_slice(), ""));
        let mut gzip = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        gzip.write_all(list).unwrap();
        let gzip = gzip.finish().unwrap();
        assert!(lists_refs(&mut gzip.as_slice(), "gzip"));
        assert!(!lists_refs(&mut gzip.as_slice(), ""));
    }
}
