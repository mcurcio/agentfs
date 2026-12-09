//! Tests only: a home on real git for the tests of the lease and the
//! transport (docs/target-architecture/future/remote-backed-rework.md,
//! "Verification"). A bare repository that advertises `atomic` (or not), a
//! `pre-receive` hook that pauses a push on a FIFO until the test releases
//! it, a client killed with its push half sent, a stale ref lock planted, an
//! operator's write, an HTTP front over `git http-backend` that can
//! redirect and logs each login it is sent, and a front that holds each
//! push and its reply until the test lets them go ([`HeldFront`]). It runs the `git` program and
//! depends on no agentfs crate, so the model, the conformance replay and the
//! engines' tests may all use it.
//!
//! Every `git` it runs has no system or global configuration
//! (`GIT_CONFIG_NOSYSTEM`, `GIT_CONFIG_GLOBAL=/dev/null`), so the home acts
//! the same on every machine.

pub mod ssh;
pub mod tls;

use std::collections::BTreeMap;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::os::unix::fs::{OpenOptionsExt as _, PermissionsExt as _};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread::JoinHandle;

/// The bare repository's name under the home's directory, and the path an
/// [`HttpHome`] serves it at.
pub(crate) const REPO: &str = "home.git";

/// `O_NONBLOCK` on Linux: a FIFO opened for writing with it fails at once
/// when no one reads it, instead of blocking.
const O_NONBLOCK: i32 = 0o4000;

/// `git` with no system or global configuration, in `dir`, with a fixed
/// author and committer.
pub fn git_command(dir: &Path) -> Command {
    let mut cmd = Command::new("git");
    cmd.current_dir(dir)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_AUTHOR_NAME", "test-home")
        .env("GIT_AUTHOR_EMAIL", "test-home@localhost")
        .env("GIT_COMMITTER_NAME", "test-home")
        .env("GIT_COMMITTER_EMAIL", "test-home@localhost")
        .env_remove("GIT_DIR")
        .stdin(Stdio::null());
    cmd
}

/// `git args` run in `dir`: its standard output, trimmed.
///
/// # Errors
///
/// `git` could not be started, or failed (its standard error).
pub fn git(dir: &Path, args: &[&str]) -> io::Result<String> {
    let out = git_command(dir).args(args).output()?;
    if !out.status.success() {
        return Err(io::Error::other(format!(
            "git {}: {}",
            args.join(" "),
            String::from_utf8_lossy(&out.stderr).trim()
        )));
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_owned())
}

/// A bare repository in a temporary directory, removed on drop.
pub struct TestHome {
    dir: tempfile::TempDir,
    repo: PathBuf,
}

impl TestHome {
    /// A home whose receive-pack advertises `atomic`, with
    /// `core.logAllRefUpdates=always`.
    ///
    /// # Errors
    ///
    /// The directory or `git init` failed.
    pub fn new() -> io::Result<Self> {
        let dir = tempfile::tempdir()?;
        let repo = dir.path().join(REPO);
        git(dir.path(), &["init", "--quiet", "--bare", REPO])?;
        for (key, value) in [
            ("core.logAllRefUpdates", "always"),
            // No maintenance after a push: each test sees only what it did.
            ("receive.autogc", "false"),
            ("gc.auto", "0"),
            // An HTTP front's pushes: `git http-backend` serves receive-pack.
            ("http.receivepack", "true"),
        ] {
            git(&repo, &["config", key, value])?;
        }
        Ok(Self { dir, repo })
    }

    /// A home whose receive-pack does not advertise `atomic`
    /// (`receive.advertiseAtomic=false`).
    ///
    /// # Errors
    ///
    /// As [`TestHome::new`].
    pub fn without_atomic() -> io::Result<Self> {
        let home = Self::new()?;
        git(&home.repo, &["config", "receive.advertiseAtomic", "false"])?;
        Ok(home)
    }

    /// The bare repository.
    pub fn path(&self) -> &Path {
        &self.repo
    }

    /// `file://` and the path.
    pub fn url(&self) -> String {
        format!("file://{}", self.repo.display())
    }

    /// Every ref and its commit's hex, as `git for-each-ref` lists them.
    ///
    /// # Errors
    ///
    /// `git` failed.
    pub fn refs(&self) -> io::Result<BTreeMap<String, String>> {
        let out = git(
            &self.repo,
            &["for-each-ref", "--format=%(refname) %(objectname)"],
        )?;
        Ok(out
            .lines()
            .filter_map(|line| line.split_once(' '))
            .map(|(name, hex)| (name.to_owned(), hex.to_owned()))
            .collect())
    }

    /// An operator's `git update-ref name to`, past every hook.
    ///
    /// # Errors
    ///
    /// `git` failed.
    pub fn operator_write(&self, name: &str, to: &str) -> io::Result<()> {
        git(&self.repo, &["update-ref", name, to]).map(drop)
    }

    /// `<name>.lock` left as a killed receive-pack leaves it.
    ///
    /// # Errors
    ///
    /// The file could not be written.
    pub fn plant_ref_lock(&self, name: &str) -> io::Result<()> {
        let lock = self.repo.join(format!("{name}.lock"));
        if let Some(parent) = lock.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(lock, b"")
    }

    /// The next push waits in `pre-receive`, its objects in quarantine,
    /// until [`Pause::release`].
    ///
    /// # Errors
    ///
    /// The hook or its FIFOs could not be made.
    pub fn pause_in_pre_receive(&self) -> io::Result<Pause> {
        let dir = tempfile::tempdir()?;
        let arrived = dir.path().join("arrived");
        let release = dir.path().join("release");
        for fifo in [&arrived, &release] {
            let status = Command::new("mkfifo").arg(fifo).status()?;
            if !status.success() {
                return Err(io::Error::other(format!("mkfifo {}", fifo.display())));
            }
        }
        self.hook(&format!(
            "rm -f \"$0\"\ncat >/dev/null\necho arrived > {}\nread line < {}\nexit 0\n",
            quoted(&arrived),
            quoted(&release)
        ))?;
        Ok(Pause {
            _dir: dir,
            arrived,
            release,
            hook: self.repo.join("hooks/pre-receive"),
            released: false,
        })
    }

    /// The next push's client is killed once its pack is sent, and its
    /// receive-pack left to finish: a reply lost after the server applied
    /// the update. The client is the nearest ancestor of the hook that is
    /// `git push` (a push to a `file://` home).
    ///
    /// # Errors
    ///
    /// The hook could not be made.
    pub fn kill_client_keep_server(&self) -> io::Result<()> {
        self.hook(
            "rm -f \"$0\"\ncat >/dev/null\npid=$PPID\n\
             while [ \"$pid\" -gt 1 ]; do\n\
             \x20 if [ \"$(tr '\\000' '\\n' < /proc/$pid/cmdline | sed -n 2p)\" = push ]; then\n\
             \x20   kill -9 \"$pid\"\n\
             \x20   while [ -e /proc/$pid ] && \
             [ \"$(sed 's/.*) //' /proc/$pid/stat | cut -c1)\" != Z ]; do sleep 0.01; done\n\
             \x20   exit 0\n\
             \x20 fi\n\
             \x20 pid=$(sed 's/.*) //' /proc/$pid/stat | cut -d' ' -f2)\n\
             done\n\
             echo 'no git push above this hook' >&2\nexit 1\n",
        )
    }

    /// A `pre-receive` hook of `body` (POSIX shell), replacing any.
    ///
    /// # Errors
    ///
    /// The hook could not be written.
    pub fn pre_receive(&self, body: &str) -> io::Result<()> {
        self.hook(body)
    }

    fn hook(&self, body: &str) -> io::Result<()> {
        let path = self.repo.join("hooks/pre-receive");
        std::fs::create_dir_all(self.repo.join("hooks"))?;
        let tmp = self.repo.join("hooks/pre-receive.tmp");
        std::fs::write(&tmp, format!("#!/bin/sh\n{body}"))?;
        std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o755))?;
        std::fs::rename(tmp, path)
    }

    /// An HTTP front over this home through `git http-backend`, on a
    /// loopback port, requiring `login` when given.
    ///
    /// # Errors
    ///
    /// The listener could not be bound.
    pub fn http(&self, login: Option<(&str, &str)>) -> io::Result<HttpHome> {
        HttpHome::serve(self.backend(login))
    }

    /// What a front over this home serves: `git http-backend`, requiring
    /// `login` when given.
    pub(crate) fn backend(&self, login: Option<(&str, &str)>) -> Serve {
        let login = login.map(|(user, password)| Login {
            user: user.to_owned(),
            header: format!("Basic {}", base64(format!("{user}:{password}").as_bytes())),
        });
        Serve::Backend {
            root: self.dir.path().to_path_buf(),
            login,
        }
    }
}

/// `path` single-quoted for the shell.
fn quoted(path: &Path) -> String {
    format!("'{}'", path.display().to_string().replace('\'', "'\\''"))
}

/// A push held in `pre-receive`.
pub struct Pause {
    /// Holds the FIFOs.
    _dir: tempfile::TempDir,
    arrived: PathBuf,
    release: PathBuf,
    hook: PathBuf,
    released: bool,
}

impl Pause {
    /// Blocks until the paused push reaches the hook.
    ///
    /// # Errors
    ///
    /// The FIFO could not be read.
    pub fn arrived(&self) -> io::Result<()> {
        let mut text = String::new();
        std::fs::File::open(&self.arrived)?.read_to_string(&mut text)?;
        Ok(())
    }

    /// Lets the paused push go on.
    ///
    /// # Errors
    ///
    /// The FIFO could not be written.
    pub fn release(mut self) -> io::Result<()> {
        self.released = true;
        let mut fifo = std::fs::OpenOptions::new()
            .write(true)
            .open(&self.release)?;
        fifo.write_all(b"go\n")
    }
}

impl Drop for Pause {
    /// A pause never released (a failed test) lets its push go, when it
    /// waits, so no test hangs on it; a hook never run is removed.
    fn drop(&mut self) {
        if self.released {
            return;
        }
        let _ = std::fs::remove_file(&self.hook);
        if let Ok(mut fifo) = std::fs::OpenOptions::new()
            .write(true)
            .custom_flags(O_NONBLOCK)
            .open(&self.release)
        {
            let _ = fifo.write_all(b"go\n");
        }
    }
}

/// The login an [`HttpHome`] requires.
#[derive(Clone)]
pub(crate) struct Login {
    user: String,
    /// The `Authorization` header's value it accepts.
    header: String,
}

/// What a front does with each request.
#[derive(Clone)]
pub(crate) enum Serve {
    /// `git http-backend` over the repositories under `root`.
    Backend { root: PathBuf, login: Option<Login> },
    /// A redirect to the same path under `to`.
    Redirect { to: String },
}

/// What a front saw.
#[derive(Default)]
pub(crate) struct Seen {
    logins: Vec<String>,
    requests: usize,
}

/// An HTTP front over a [`TestHome`], or a redirect to one.
pub struct HttpHome {
    url: String,
    seen: Arc<Mutex<Seen>>,
    stopping: Arc<AtomicBool>,
    port: u16,
    accept: Option<JoinHandle<()>>,
}

impl HttpHome {
    /// A front at another loopback port that answers every request with a
    /// redirect to `to`.
    ///
    /// # Errors
    ///
    /// The listener could not be bound.
    pub fn redirecting_to(to: &HttpHome) -> io::Result<HttpHome> {
        let base = to.url.strip_suffix(&format!("/{REPO}")).unwrap_or(&to.url);
        Self::serve(Serve::Redirect {
            to: base.to_owned(),
        })
    }

    /// `http://127.0.0.1:<port>/home.git`.
    pub fn url(&self) -> &str {
        &self.url
    }

    /// Every `Authorization` header this front was sent, in order.
    pub fn logins_seen(&self) -> Vec<String> {
        self.seen
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .logins
            .clone()
    }

    /// How many requests this front was sent.
    pub fn requests_seen(&self) -> usize {
        self.seen
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .requests
    }

    fn serve(serve: Serve) -> io::Result<HttpHome> {
        Self::serve_over(serve, None)
    }

    /// A front for `serve`, over TLS with `tls` when given (`https://`).
    pub(crate) fn serve_over(
        serve: Serve,
        tls: Option<Arc<rustls::ServerConfig>>,
    ) -> io::Result<HttpHome> {
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let port = listener.local_addr()?.port();
        let scheme = if tls.is_some() { "https" } else { "http" };
        let seen = Arc::new(Mutex::new(Seen::default()));
        let stopping = Arc::new(AtomicBool::new(false));
        let accept = {
            let seen = Arc::clone(&seen);
            let stopping = Arc::clone(&stopping);
            std::thread::spawn(move || {
                for stream in listener.incoming() {
                    if stopping.load(Ordering::SeqCst) {
                        break;
                    }
                    let Ok(stream) = stream else { continue };
                    let serve = serve.clone();
                    let seen = Arc::clone(&seen);
                    let tls = tls.clone();
                    std::thread::spawn(move || {
                        let _ = match tls {
                            None => answer(stream, &serve, &seen),
                            Some(tls) => tls::answer(tls, stream, &serve, &seen),
                        };
                    });
                }
            })
        };
        Ok(HttpHome {
            url: format!("{scheme}://127.0.0.1:{port}/{REPO}"),
            seen,
            stopping,
            port,
            accept: Some(accept),
        })
    }
}

impl Drop for HttpHome {
    fn drop(&mut self) {
        self.stopping.store(true, Ordering::SeqCst);
        // Wakes the accepting thread, which then sees the stop.
        let _ = TcpStream::connect(("127.0.0.1", self.port));
        if let Some(accept) = self.accept.take() {
            let _ = accept.join();
        }
    }
}

/// One request read: its method, target, headers (names lowercased) and
/// body (de-chunked).
struct Request {
    method: String,
    target: String,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

impl Request {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(n, _)| n == name)
            .map(|(_, v)| v.as_str())
    }
}

/// One connection's one request answered; the connection is closed after.
fn answer(stream: TcpStream, serve: &Serve, seen: &Mutex<Seen>) -> io::Result<()> {
    let mut reader = BufReader::new(stream);
    answer_on(&mut reader, serve, seen)?;
    let out = reader.get_mut();
    out.flush()?;
    out.shutdown(Shutdown::Both)
}

/// One request read from `reader` and answered on its stream.
pub(crate) fn answer_on<S: Read + Write>(
    reader: &mut BufReader<S>,
    serve: &Serve,
    seen: &Mutex<Seen>,
) -> io::Result<()> {
    let Some(request) = read_request(reader)? else {
        return Ok(());
    };
    {
        let mut seen = seen.lock().unwrap_or_else(PoisonError::into_inner);
        seen.requests += 1;
        if let Some(auth) = request.header("authorization") {
            seen.logins.push(auth.to_owned());
        }
    }
    let out = reader.get_mut();
    match serve {
        Serve::Redirect { to } => {
            let location = format!("{to}{}", request.target);
            write!(
                out,
                "HTTP/1.1 302 Found\r\nLocation: {location}\r\nContent-Length: 0\r\n\
                 Connection: close\r\n\r\n"
            )?;
        }
        Serve::Backend { root, login } => {
            if let Some(login) = login
                && request.header("authorization") != Some(login.header.as_str())
            {
                write!(
                    out,
                    "HTTP/1.1 401 Unauthorized\r\nWWW-Authenticate: Basic realm=\"home\"\r\n\
                     Content-Length: 0\r\nConnection: close\r\n\r\n"
                )?;
            } else {
                let user = login.as_ref().map_or("anonymous", |l| l.user.as_str());
                backend(&request, root, user, out)?;
            }
        }
    }
    out.flush()
}

/// The request on `reader`, or none at end of input. A `100-continue` is
/// answered on its stream before the body is read.
fn read_request<S: Read + Write>(reader: &mut BufReader<S>) -> io::Result<Option<Request>> {
    let mut line = String::new();
    if reader.read_line(&mut line)? == 0 {
        return Ok(None);
    }
    let mut parts = line.split_whitespace();
    let method = parts.next().unwrap_or_default().to_owned();
    let target = parts.next().unwrap_or_default().to_owned();
    let mut headers = Vec::new();
    loop {
        let mut header = String::new();
        if reader.read_line(&mut header)? == 0 {
            break;
        }
        let header = header.trim_end();
        if header.is_empty() {
            break;
        }
        if let Some((name, value)) = header.split_once(':') {
            headers.push((name.trim().to_ascii_lowercase(), value.trim().to_owned()));
        }
    }
    let mut request = Request {
        method,
        target,
        headers,
        body: Vec::new(),
    };
    if request
        .header("expect")
        .is_some_and(|e| e.eq_ignore_ascii_case("100-continue"))
    {
        reader
            .get_mut()
            .write_all(b"HTTP/1.1 100 Continue\r\n\r\n")?;
    }
    if request
        .header("transfer-encoding")
        .is_some_and(|t| t.eq_ignore_ascii_case("chunked"))
    {
        request.body = chunked(reader)?;
    } else if let Some(len) = request
        .header("content-length")
        .and_then(|l| l.parse::<usize>().ok())
    {
        let mut body = vec![0; len];
        reader.read_exact(&mut body)?;
        request.body = body;
    }
    Ok(Some(request))
}

/// A chunked body, de-chunked.
fn chunked<S: Read>(reader: &mut BufReader<S>) -> io::Result<Vec<u8>> {
    let mut body = Vec::new();
    loop {
        let mut size = String::new();
        reader.read_line(&mut size)?;
        let size = size.trim().split(';').next().unwrap_or_default();
        let size = usize::from_str_radix(size, 16)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        if size == 0 {
            // The trailers, up to the blank line.
            loop {
                let mut trailer = String::new();
                if reader.read_line(&mut trailer)? == 0 || trailer.trim().is_empty() {
                    return Ok(body);
                }
            }
        }
        let start = body.len();
        body.resize(start + size, 0);
        reader.read_exact(&mut body[start..])?;
        let mut crlf = [0; 2];
        reader.read_exact(&mut crlf)?;
    }
}

/// `request` run through `git http-backend` as a CGI over the repositories
/// under `root`, as `user`, its answer written to `out`.
fn backend(request: &Request, root: &Path, user: &str, out: &mut impl Write) -> io::Result<()> {
    let (path, query) = request
        .target
        .split_once('?')
        .unwrap_or((request.target.as_str(), ""));
    let mut cmd = git_command(root);
    cmd.arg("http-backend")
        .env("GIT_PROJECT_ROOT", root)
        .env("GIT_HTTP_EXPORT_ALL", "1")
        .env("REQUEST_METHOD", &request.method)
        .env("PATH_INFO", path)
        .env("QUERY_STRING", query)
        .env("REMOTE_USER", user)
        .env("REMOTE_ADDR", "127.0.0.1")
        .env("CONTENT_LENGTH", request.body.len().to_string())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    if let Some(kind) = request.header("content-type") {
        cmd.env("CONTENT_TYPE", kind);
    }
    if let Some(encoding) = request.header("content-encoding") {
        cmd.env("HTTP_CONTENT_ENCODING", encoding);
    }
    if let Some(protocol) = request.header("git-protocol") {
        cmd.env("GIT_PROTOCOL", protocol);
    }
    let mut child = cmd.spawn()?;
    let body = request.body.clone();
    let mut stdin = child.stdin.take();
    let writer = std::thread::spawn(move || {
        if let Some(stdin) = stdin.as_mut() {
            let _ = stdin.write_all(&body);
        }
    });
    let output = child.wait_with_output()?;
    let _ = writer.join();
    let cgi = output.stdout;
    let split = cgi
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .map(|at| (at, 4))
        .or_else(|| cgi.windows(2).position(|w| w == b"\n\n").map(|at| (at, 2)));
    let (head, body) = match split {
        Some((at, len)) => (&cgi[..at], &cgi[at + len..]),
        None => (&cgi[..0], &cgi[..]),
    };
    let head = String::from_utf8_lossy(head);
    let mut status = "200 OK".to_owned();
    let mut headers = String::new();
    for line in head.lines() {
        if let Some(value) = line.strip_prefix("Status:") {
            status = value.trim().to_owned();
        } else if !line.is_empty() {
            headers.push_str(line);
            headers.push_str("\r\n");
        }
    }
    write!(
        out,
        "HTTP/1.1 {status}\r\n{headers}Content-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    )?;
    out.write_all(body)
}

/// Standard base64 of `bytes`, padded.
fn base64(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    for chunk in bytes.chunks(3) {
        let b = [
            chunk[0],
            chunk.get(1).copied().unwrap_or(0),
            chunk.get(2).copied().unwrap_or(0),
        ];
        let n = (u32::from(b[0]) << 16) | (u32::from(b[1]) << 8) | u32::from(b[2]);
        for i in 0..4 {
            if i <= chunk.len() {
                out.push(char::from(ALPHABET[(n >> (18 - 6 * i)) as usize & 63]));
            } else {
                out.push('=');
            }
        }
    }
    out
}

/// An HTTP front over a [`TestHome`] whose pushes the test holds: the
/// network between one client and its home. A receive-pack request waits at
/// the front unsent until [`HeldPush::apply`]; its answer waits until
/// [`HeldPush::deliver`]; [`HeldPush::lose`] closes the client's connection,
/// so the client ends at once whether the push applied or not. Fetches, a
/// push's advertisement and a receive-pack request whose body is a lone
/// flush packet (git's probe before a large pack) are served at once, as
/// [`TestHome::http`] serves them. Dropped, the front stops as an
/// [`HttpHome`] does.
///
/// The interface is frozen by slice S10's re-cut
/// (docs/target-architecture/future/remote-backed-rework.md, "S10"); the
/// slice writes the bodies.
pub struct HeldFront {
    url: String,
}

impl HeldFront {
    /// `http://127.0.0.1:<port>/home.git`.
    pub fn url(&self) -> &str {
        &self.url
    }
}

/// One receive-pack request held at a [`HeldFront`], with its client's
/// connection.
pub struct HeldPush {
    _private: (),
}

#[allow(
    clippy::unused_self,
    clippy::needless_pass_by_ref_mut,
    clippy::needless_pass_by_value,
    reason = "slice S10's re-cut froze the interface; the slice writes the bodies"
)]
impl HeldPush {
    /// The request sent to the home and its answer read, held for the
    /// client; a second call does nothing.
    ///
    /// # Errors
    ///
    /// The home could not be run.
    pub fn apply(&mut self) -> io::Result<()> {
        todo!()
    }

    /// The client's connection closed now: the client ends, its reply
    /// lost. A request not yet applied still applies at
    /// [`HeldPush::apply`], its answer then dropped.
    pub fn lose(&mut self) {
        todo!()
    }

    /// Applied if not yet, the answer written to the client (none after
    /// [`HeldPush::lose`]), and the connection closed.
    ///
    /// # Errors
    ///
    /// The home could not be run, or the answer could not be written.
    pub fn deliver(self) -> io::Result<()> {
        todo!()
    }
}

#[allow(
    unused_variables,
    clippy::unused_self,
    reason = "slice S10's re-cut froze the interface; the slice writes the bodies"
)]
impl TestHome {
    /// A [`HeldFront`] over this home, without a login: `on_push` is handed
    /// each receive-pack request that reaches it, in arrival order, on the
    /// front's own thread.
    ///
    /// # Errors
    ///
    /// The listener could not be bound.
    pub fn held_front(
        &self,
        on_push: impl Fn(HeldPush) + Send + Sync + 'static,
    ) -> io::Result<HeldFront> {
        todo!()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base64_is_the_standard_padded_alphabet() {
        assert_eq!(base64(b"user:pass"), "dXNlcjpwYXNz");
        assert_eq!(base64(b"a"), "YQ==");
        assert_eq!(base64(b"ab"), "YWI=");
    }

    #[test]
    fn a_home_advertises_atomic_unless_made_without() {
        let home = TestHome::new().unwrap();
        let without = TestHome::without_atomic().unwrap();
        let advertised = |home: &TestHome| {
            git(home.path(), &["config", "--get", "receive.advertiseAtomic"]).ok()
        };
        assert_eq!(advertised(&home), None);
        assert_eq!(advertised(&without).as_deref(), Some("false"));
        assert!(home.url().starts_with("file:///"));
        assert!(home.refs().unwrap().is_empty());
    }
}
