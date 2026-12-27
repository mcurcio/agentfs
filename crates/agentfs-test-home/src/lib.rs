//! Tests only: a home on real git for the tests of the lease and the
//! transport (docs/remotes.md). A bare repository that advertises `atomic`
//! (or not), a `pre-receive` hook that pauses a push on a FIFO until the
//! test releases
//! it, a client killed with its push half sent, a stale ref lock planted, an
//! operator's write, an HTTP front over `git http-backend` that can
//! redirect, logs each login it is sent and can start each pack late, and a front that holds each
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

/// The pack-objects hook [`TestHome::slow_packs`] writes beside the
/// repository.
const PACK_HOOK: &str = "pack-objects-hook";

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

/// `size` bytes git cannot compress, told apart by `seed`.
#[must_use]
pub fn random(seed: u64, size: usize) -> Vec<u8> {
    let mut state = seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1;
    std::iter::repeat_with(|| {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        state.to_le_bytes()
    })
    .flatten()
    .take(size)
    .collect()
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

    /// Every pack an [`HttpHome`] over this home serves for a fetch starts
    /// `delay` late: `git pack-objects` runs behind a hook that sleeps
    /// first (`uploadpack.packObjectsHook`). The listing of refs is not
    /// delayed, so a fetch answers at once and then moves slowly.
    ///
    /// # Errors
    ///
    /// The hook could not be written.
    pub fn slow_packs(&self, delay: std::time::Duration) -> io::Result<()> {
        let path = self.dir.path().join(PACK_HOOK);
        std::fs::write(
            &path,
            format!("#!/bin/sh\nsleep {}\nexec \"$@\"\n", delay.as_secs_f64()),
        )?;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755))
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
    /// `git http-backend` over the repositories under `root`, without a
    /// login, each receive-pack request with a pack handed to `on_push`
    /// unsent ([`HeldFront`]).
    Held { root: PathBuf, on_push: OnPush },
}

/// What a [`HeldFront`] hands each push it holds to.
pub(crate) type OnPush = Arc<dyn Fn(HeldPush) + Send + Sync>;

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

    /// A receive-pack request that carries commands: not the push's
    /// advertisement, nor the lone flush packet git sends to probe before
    /// a large pack.
    fn is_pack_push(&self) -> bool {
        let path = self
            .target
            .split_once('?')
            .map_or(self.target.as_str(), |(p, _)| p);
        self.method == "POST" && path.ends_with("/git-receive-pack") && self.body != b"0000"
    }
}

/// One connection's one request answered; the connection is closed after.
/// A push a [`HeldFront`] holds is handed on with its connection instead.
fn answer(stream: TcpStream, serve: &Serve, seen: &Mutex<Seen>) -> io::Result<()> {
    let mut reader = BufReader::new(stream);
    if let Serve::Held { root, on_push } = serve {
        let Some(request) = read_request(&mut reader)? else {
            return Ok(());
        };
        saw(seen, &request);
        if request.is_pack_push() {
            on_push(HeldPush {
                request,
                stream: Some(reader.into_inner()),
                root: root.clone(),
                answer: None,
            });
            return Ok(());
        }
        respond(&request, serve, reader.get_mut())?;
    } else {
        answer_on(&mut reader, serve, seen)?;
    }
    let out = reader.get_mut();
    out.flush()?;
    out.shutdown(Shutdown::Both)
}

/// `request` counted, and its login kept.
fn saw(seen: &Mutex<Seen>, request: &Request) {
    let mut seen = seen.lock().unwrap_or_else(PoisonError::into_inner);
    seen.requests += 1;
    if let Some(auth) = request.header("authorization") {
        seen.logins.push(auth.to_owned());
    }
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
    saw(seen, &request);
    respond(&request, serve, reader.get_mut())
}

/// `request` answered on `out` as `serve` says.
fn respond(request: &Request, serve: &Serve, out: &mut impl Write) -> io::Result<()> {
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
                backend(request, root, user, out)?;
            }
        }
        Serve::Held { root, .. } => backend(request, root, "anonymous", out)?,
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
    let hook = root.join(PACK_HOOK);
    if hook.exists() {
        // Command-line scope: git runs this hook only from protected config.
        cmd.env("GIT_CONFIG_COUNT", "1")
            .env("GIT_CONFIG_KEY_0", "uploadpack.packObjectsHook")
            .env("GIT_CONFIG_VALUE_0", &hook);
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
pub struct HeldFront {
    front: HttpHome,
}

impl HeldFront {
    /// `http://127.0.0.1:<port>/home.git`.
    pub fn url(&self) -> &str {
        self.front.url()
    }
}

/// One receive-pack request held at a [`HeldFront`], with its client's
/// connection. Dropped, its connection closes and the request is never
/// sent.
pub struct HeldPush {
    request: Request,
    /// The client's connection; none once lost or delivered.
    stream: Option<TcpStream>,
    /// The repositories `git http-backend` serves.
    root: PathBuf,
    /// The home's answer, once applied.
    answer: Option<Vec<u8>>,
}

/// One ref update a receive-pack request carries: `name` moved from `old`
/// to `new` (a deletion's `new` is all zeros).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RefUpdate {
    pub old: String,
    pub new: String,
    pub name: String,
}

impl RefUpdate {
    /// Whether the update deletes its ref.
    pub fn deletes(&self) -> bool {
        self.new.bytes().all(|b| b == b'0')
    }
}

impl HeldPush {
    /// The ref updates the request carries, in its order: its command
    /// lines, read up to their flush packet (git's pack protocol, "Reference
    /// Update Request").
    pub fn updates(&self) -> Vec<RefUpdate> {
        let mut out = Vec::new();
        let mut rest = self.request.body.as_slice();
        while let Some(len) = rest
            .get(..4)
            .and_then(|h| std::str::from_utf8(h).ok())
            .and_then(|h| usize::from_str_radix(h, 16).ok())
        {
            if len < 4 || rest.len() < len {
                break;
            }
            let line = &rest[4..len];
            rest = &rest[len..];
            let line = line.split(|&b| b == 0).next().unwrap_or_default();
            let line = String::from_utf8_lossy(line);
            let mut words = line.trim_end_matches('\n').splitn(3, ' ');
            if let (Some(old), Some(new), Some(name)) = (words.next(), words.next(), words.next()) {
                out.push(RefUpdate {
                    old: old.to_owned(),
                    new: new.to_owned(),
                    name: name.to_owned(),
                });
            }
        }
        out
    }

    /// The request sent to the home and its answer read, held for the
    /// client; a second call does nothing.
    ///
    /// # Errors
    ///
    /// The home could not be run.
    pub fn apply(&mut self) -> io::Result<()> {
        if self.answer.is_none() {
            let mut answer = Vec::new();
            backend(&self.request, &self.root, "anonymous", &mut answer)?;
            self.answer = Some(answer);
        }
        Ok(())
    }

    /// What the home answered, once applied.
    pub fn answer(&self) -> Option<std::borrow::Cow<'_, str>> {
        self.answer.as_deref().map(String::from_utf8_lossy)
    }

    /// The client's connection closed now: the client ends, its reply
    /// lost. A request not yet applied still applies at
    /// [`HeldPush::apply`], its answer then dropped.
    pub fn lose(&mut self) {
        if let Some(stream) = self.stream.take() {
            let _ = stream.shutdown(Shutdown::Both);
        }
    }

    /// Applied if not yet, the answer written to the client (none after
    /// [`HeldPush::lose`]), and the connection closed.
    ///
    /// # Errors
    ///
    /// The home could not be run, or the answer could not be written.
    pub fn deliver(mut self) -> io::Result<()> {
        self.apply()?;
        if let (Some(mut stream), Some(answer)) = (self.stream.take(), self.answer.as_ref()) {
            stream.write_all(answer)?;
            stream.flush()?;
            stream.shutdown(Shutdown::Both)?;
        }
        Ok(())
    }
}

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
        let front = HttpHome::serve(Serve::Held {
            root: self.dir.path().to_path_buf(),
            on_push: Arc::new(on_push),
        })?;
        Ok(HeldFront { front })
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

    use std::process::{Child, ExitStatus};
    use std::sync::mpsc;
    use std::time::Duration;

    /// How long a held front's test waits for an event before it fails.
    const WAIT: Duration = Duration::from_secs(20);

    /// A home behind a held front, its held pushes on a channel, and a
    /// client repository with one commit.
    struct Held {
        home: TestHome,
        front: HeldFront,
        pushes: mpsc::Receiver<HeldPush>,
        client: tempfile::TempDir,
    }

    fn held() -> Held {
        let home = TestHome::new().unwrap();
        let (sent, pushes) = mpsc::channel();
        let sent = Mutex::new(sent);
        let front = home
            .held_front(move |push| {
                let _ = sent
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .send(push);
            })
            .unwrap();
        let client = tempfile::tempdir().unwrap();
        git(client.path(), &["init", "-q"]).unwrap();
        git(
            client.path(),
            &["commit", "-q", "--allow-empty", "-m", "one"],
        )
        .unwrap();
        Held {
            home,
            front,
            pushes,
            client,
        }
    }

    impl Held {
        /// `git push <front> HEAD:refs/heads/main`, running.
        fn push(&self) -> Child {
            git_command(self.client.path())
                .args(["push", "-q", self.front.url(), "HEAD:refs/heads/main"])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .unwrap()
        }

        fn held(&self) -> HeldPush {
            self.pushes
                .recv_timeout(WAIT)
                .expect("a push held at the front")
        }

        fn landed(&self) -> bool {
            self.home.refs().unwrap().contains_key("refs/heads/main")
        }
    }

    /// The client's end, waited on a thread so a client that never ends
    /// fails the test.
    fn ended(child: Child) -> ExitStatus {
        let (sent, got) = mpsc::channel();
        std::thread::spawn(move || {
            let mut child = child;
            let _ = sent.send(child.wait().unwrap());
        });
        got.recv_timeout(WAIT).expect("the client ended")
    }

    #[test]
    fn held_front_holds_a_push_unsent_until_apply_and_its_answer_until_deliver() {
        let h = held();
        let mut client = h.push();
        let mut push = h.held();
        assert!(!h.landed(), "a held push is not sent");
        push.apply().unwrap();
        assert!(h.landed(), "an applied push lands");
        assert!(
            client.try_wait().unwrap().is_none(),
            "the client waits for its answer"
        );
        push.apply().unwrap();
        push.deliver().unwrap();
        assert!(ended(client).success());
    }

    #[test]
    fn held_front_lose_before_apply_ends_the_client_and_still_applies() {
        let h = held();
        let client = h.push();
        let mut push = h.held();
        push.lose();
        assert!(!ended(client).success(), "a lost reply fails the client");
        assert!(!h.landed());
        push.apply().unwrap();
        assert!(h.landed(), "the lost push lands at its apply");
        push.deliver().unwrap();
    }

    #[test]
    fn held_front_lose_after_apply_ends_the_client_with_the_update_landed() {
        let h = held();
        let client = h.push();
        let mut push = h.held();
        push.apply().unwrap();
        push.lose();
        assert!(!ended(client).success());
        assert!(h.landed());
    }

    #[test]
    fn held_front_names_a_held_pushs_updates() {
        let h = held();
        let head = git(h.client.path(), &["rev-parse", "HEAD"]).unwrap();
        let client = h.push();
        let mut push = h.held();
        assert_eq!(
            push.updates(),
            [RefUpdate {
                old: "0".repeat(40),
                new: head.trim().to_owned(),
                name: "refs/heads/main".to_owned(),
            }]
        );
        assert!(!push.updates()[0].deletes());
        push.lose();
        assert!(!ended(client).success());
    }

    #[test]
    fn held_front_serves_a_fetch_at_once() {
        let h = held();
        let head = git(h.client.path(), &["rev-parse", "HEAD"]).unwrap();
        git(
            h.client.path(),
            &["push", "-q", &h.home.url(), "HEAD:refs/heads/main"],
        )
        .unwrap();
        let listed = git(h.client.path(), &["ls-remote", h.front.url()]).unwrap();
        assert!(listed.contains(&head), "{listed}");
        git(h.client.path(), &["fetch", "-q", h.front.url(), "main"]).unwrap();
        assert!(h.pushes.try_recv().is_err(), "nothing held");
    }
}
