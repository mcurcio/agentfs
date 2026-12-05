//! `agentfs serve-git`: a tree volume as a git server for its patch queue
//! (docs/patches.md, "Serving the queue over git").
//!
//! The owner, 2026-10-28: "agentfs should be a legitimate git server, and
//! its up to the specific use case to wire up the relationship of the
//! various distributed remotes"; "git protocol is ideal".
//!
//! - **Transport.** git's smart HTTP, served by git's own CGI program, `git
//!   http-backend`, behind a small HTTP/1.1 server in the binary
//!   (`tiny_http`). Only the smart endpoints are served
//!   (`GET /info/refs?service=...`, `POST /git-upload-pack`, `POST
//!   /git-receive-pack`), never dumb HTTP, which would hand out every
//!   object. Every pusher speaks plain git.
//! - **One producer contract.** A fetch lists what a plain git remote
//!   carrying the volume and holding its inbox lists to `patch submit`
//!   ([`inbox::producer_refs`]): the root's head, the Patches row and every
//!   patch in the inbox, under the volume's prefix, read only. Each fetch
//!   request is served from a scratch repository under `serve-git/` holding
//!   just those refs, read from `history.git` and `inbox.git` at that
//!   request, whose objects are theirs through alternates ([`Scratch`]):
//!   made under a new name, written with no fsync and removed when the
//!   request ends, so nothing is cached; a start sweeps what a killed
//!   process left ([`sweep`]). Only the engine writes
//!   `history.git`: nothing here does. Listing names does not limit
//!   objects: a pusher can fetch any object of either repository whose id
//!   it knows (gitnamespaces(7) "SECURITY"). Every client is a pusher the
//!   operator configured, and the threat is mistakes, not malice, so this
//!   is kept.
//! - **Pushes** go into `<state>/inbox.git` ([`InboxRepo`]), which borrows
//!   `history.git`'s objects as an alternate, so a push sends only new
//!   objects.
//! - **The patch source.** It refuses to start while
//!   `agentfs.patchRemote` names a remote: that remote's inbox, not
//!   pushers, would be the queue. It takes no lock: git writes the inbox's
//!   refs with its own lock files, as a push to a `file://` remote does.
//! - **Pushers.** Every request authenticates as an `[agentfsPusher]` of the
//!   operator settings ([`agentfs_core::patch::admit`]): HTTP Basic with the
//!   pusher's name and token, or a bearer token; otherwise 401. git runs
//!   with the pusher's name as `REMOTE_USER`.
//! - **Admit before keeping.** `git receive-pack` runs with
//!   `core.hooksPath` set to agentfs's own hooks in the state area
//!   (`serve-git/hooks`, `0700`, written at each start): `pre-receive` is
//!   [`admit_hook`], which refuses the whole push unless every update is a
//!   create of `inbox/<n>`, or an update of one not landed, by a pusher
//!   with `offer` (and `barrier` for a barrier), whose tip reads as a patch
//!   ([`InboxRepo::read_patch`] with no unfit reason). It reads the pushed
//!   objects while git still holds them in quarantine; a refused push's
//!   objects are discarded. It judges and lands nothing: the next patch run
//!   does (`agentfs patch apply`, or a boot).
//!
//! Costs: plain HTTP only (TLS belongs to a fronting proxy), one volume per
//! process, no SSH transport. Request bodies are spooled to a file under
//! the state area before git reads them. Under the sidecar the workload
//! can reach the port, but the tokens live outside the mount.

use std::fs::{self, File, OpenOptions};
use std::io::{self, BufRead, BufReader, Read, Seek, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Child, ExitCode, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result, anyhow, bail};
use tiny_http::{Header, Method, Response, Server, StatusCode};

use agentfs_contracts::patches::{HoldReason, InboxPatch, PatchNumber, Unfit, Verdict};
use agentfs_contracts::replication::{CommitId, Prefix};
use agentfs_core::patch::admit::{self, Pusher, Right};
use agentfs_engine::inbox::{self, InboxRepo};
use agentfs_engine::operator_settings::{self, OperatorSettings};
use agentfs_engine::patch_store;
use agentfs_git::git_cli;
use agentfs_os::file_lock::{FileLock, Mode};

use crate::daemon::Daemon;
use crate::launcher;

/// How long a stopping `serve-git` waits for requests in progress.
pub(crate) const SHUTDOWN_GRACE: Duration = Duration::from_secs(10);

/// serve-git's own directory in the state area: its hooks, spooled request
/// bodies and the pre-receive hook's scratch repositories.
const DIR: &str = "serve-git";

/// Its git hooks, under [`DIR`].
const HOOKS: &str = "hooks";

/// The volume's history repository in the state area, whose objects
/// fetches read.
const HISTORY: &str = "history.git";

/// The all-zero object id git gives a created or deleted ref's other side.
const ZERO: &str = "0000000000000000000000000000000000000000";

/// One repository `serve-git` hands to `git http-backend`.
struct Repo {
    dir: PathBuf,
    /// `-c` settings for `git http-backend`.
    config: Vec<String>,
}

/// Who `serve-git`'s requests are answered with.
struct Backend {
    git: PathBuf,
    /// The state area, absolute.
    state: PathBuf,
    /// The volume's prefix, under which a fetch lists its refs.
    prefix: Prefix,
    /// A fetch's `-c` settings, for its scratch repository.
    fetch: Vec<String>,
    /// Pushes: `inbox.git`.
    push: Repo,
    /// Numbers spooled bodies apart.
    scratch: AtomicU64,
}

/// `agentfs serve-git --listen ADDR` (see the module docs): serves until
/// SIGINT or SIGTERM, then waits up to `shutdown_grace` for requests in
/// progress. Exit 1, before it listens, for a state area that holds no
/// tree volume, a patch remote, pushers it cannot read or no `git`.
pub(crate) fn serve(state: &Path, listen: &str, shutdown_grace: Duration) -> Result<ExitCode> {
    let daemon = Daemon::start()?;
    let identity = match launcher::found(state)? {
        Ok(identity) => identity,
        Err(code) => return Ok(code),
    };
    let state = state
        .canonicalize()
        .with_context(|| format!("the state area {}", state.display()))?;
    let patches = OperatorSettings::read(&state)
        .context("reading the operator settings")?
        .patches()?;
    if let Some(remote) = patches.remote {
        bail!(
            "serve-git is the volume's patch source, but agentfs.patchRemote is the remote {:?} \
             (its inbox would be the queue): set agentfs.patchRemote = none",
            remote.name.as_str()
        );
    }
    pushers(&state)?;
    let git = git_cli::find_git().ok_or_else(|| {
        anyhow!(
            "serve-git runs `git http-backend`: no git in {}",
            git_cli::GIT_PATH
        )
    })?;
    let prefix = Prefix::of(&identity.name);
    let inbox = InboxRepo::ensure(&state, &prefix).context("opening the inbox")?;
    let hooks = install_hooks(&state)?;
    let swept = sweep(&state);
    if swept > 0 {
        eprintln!("serve-git: removed {swept} scratch entr(ies) a stopped process left in {DIR}/");
    }
    let server = Server::http(listen).map_err(|e| anyhow!("listening on {listen}: {e}"))?;
    let address = server
        .server_addr()
        .to_ip()
        .map_or_else(|| listen.to_owned(), |a| a.to_string());
    let backend = Arc::new(Backend {
        git,
        fetch: fetch_config(),
        push: Repo {
            dir: inbox.path().to_owned(),
            config: push_config(&hooks),
        },
        state,
        prefix,
        scratch: AtomicU64::new(0),
    });
    println!("serve-git: listening on http://{address}/");
    io::stdout().flush()?;

    let server = Arc::new(server);
    let in_flight = Arc::new((Mutex::new(0usize), Condvar::new()));
    let accept = {
        let (server, in_flight, backend) = (server.clone(), in_flight.clone(), backend.clone());
        std::thread::Builder::new()
            .name("agentfs-serve-git".into())
            .spawn(move || {
                for request in server.incoming_requests() {
                    *lock(&in_flight.0) += 1;
                    let (flight, backend) = (in_flight.clone(), backend.clone());
                    let spawned = std::thread::Builder::new()
                        .name("agentfs-git-request".into())
                        .spawn(move || {
                            handle(&backend, request);
                            *lock(&flight.0) -= 1;
                            flight.1.notify_all();
                        });
                    if spawned.is_err() {
                        *lock(&in_flight.0) -= 1;
                    }
                }
            })?
    };
    let wake = daemon.wait();
    eprintln!("serve-git: {}; stopping", crate::describe_wake(wake));
    server.unblock();
    let _ = accept.join();
    let deadline = Instant::now() + shutdown_grace;
    let mut count = lock(&in_flight.0);
    while *count > 0 && Instant::now() < deadline {
        count = in_flight
            .1
            .wait_timeout(count, deadline.saturating_duration_since(Instant::now()))
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .0;
    }
    if *count > 0 {
        eprintln!(
            "serve-git: {} request(s) still running at the grace's end",
            *count
        );
    }
    Ok(ExitCode::SUCCESS)
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// The volume's pushers, read now from the operator settings
/// (`<state>/config`); none when the file does not exist.
fn pushers(state: &Path) -> Result<Vec<Pusher>> {
    let path = state.join(operator_settings::FILE);
    if !path.exists() {
        return Ok(Vec::new());
    }
    let config =
        git2::Config::open(&path).with_context(|| format!("reading {}", path.display()))?;
    Ok(admit::pushers(&config)?)
}

/// The `-c` settings every `git http-backend` runs with: smart HTTP only,
/// and no gc (the engine repacks `history.git`; the inbox is small).
fn common_config() -> Vec<String> {
    vec![
        "http.getanyfile=false".to_owned(),
        "receive.autogc=false".to_owned(),
        "gc.auto=0".to_owned(),
    ]
}

/// A fetch's settings: upload-pack only, on a scratch repository that
/// holds only the refs it shows; its `HEAD`, which names no ref of the
/// volume, is hidden.
fn fetch_config() -> Vec<String> {
    let mut config = common_config();
    config.extend([
        "http.uploadpack=true".to_owned(),
        "http.receivepack=false".to_owned(),
        "transfer.hideRefs=HEAD".to_owned(),
    ]);
    config
}

/// A push's settings: receive-pack only, agentfs's hooks, and objects and
/// refs durable before the push is acknowledged.
fn push_config(hooks: &Path) -> Vec<String> {
    let mut config = common_config();
    config.extend([
        "http.uploadpack=false".to_owned(),
        "http.receivepack=true".to_owned(),
        format!("core.hooksPath={}", hooks.display()),
        "core.fsync=committed".to_owned(),
    ]);
    config
}

/// `'...'` for sh.
fn sh_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', r"'\''"))
}

/// serve-git's directory under the state area (`0700`), made when missing.
fn own_dir(state: &Path, under: &str) -> io::Result<PathBuf> {
    let dir = state.join(DIR).join(under);
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&dir)?;
    fs::set_permissions(state.join(DIR), fs::Permissions::from_mode(0o700))?;
    Ok(dir)
}

/// Writes `pre-receive` into `serve-git/hooks` (`0700`), replaced whole;
/// returns the directory.
fn install_hooks(state: &Path) -> Result<PathBuf> {
    let dir = own_dir(state, HOOKS).with_context(|| format!("creating {DIR}/{HOOKS}"))?;
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o700))?;
    let exe = std::env::current_exe().context("finding the agentfs binary")?;
    let script = format!(
        "#!/bin/sh\n# Written by agentfs serve-git at each start.\nexec {} --state {} serve-git \
         admit\n",
        sh_quote(&exe.to_string_lossy()),
        sh_quote(&state.to_string_lossy()),
    );
    let path = dir.join("pre-receive");
    let tmp = dir.join(".pre-receive.tmp");
    let _ = fs::remove_file(&tmp);
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o700)
        .open(&tmp)
        .with_context(|| format!("writing {}", tmp.display()))?;
    file.write_all(script.as_bytes())?;
    file.sync_all()?;
    drop(file);
    fs::rename(&tmp, &path).with_context(|| format!("writing {}", path.display()))?;
    Ok(dir)
}

/// A request's header, by name (any case).
fn header<'r>(request: &'r tiny_http::Request, name: &str) -> Option<&'r str> {
    request
        .headers()
        .iter()
        .find(|h| h.field.as_str().as_str().eq_ignore_ascii_case(name))
        .map(|h| h.value.as_str())
}

fn plain(status: u16, body: impl Into<Vec<u8>>) -> Response<io::Cursor<Vec<u8>>> {
    let mut body = body.into();
    body.push(b'\n');
    Response::from_data(body)
        .with_status_code(status)
        .with_header(content_type("text/plain; charset=utf-8"))
}

fn content_type(value: &str) -> Header {
    // A fixed, valid header: cannot fail.
    Header::from_bytes(&b"Content-Type"[..], value.as_bytes())
        .unwrap_or_else(|()| unreachable!("a valid header"))
}

fn handle(backend: &Backend, request: tiny_http::Request) {
    let url = request.url().to_owned();
    let (path, query) = url.split_once('?').unwrap_or((url.as_str(), ""));
    let pushers = match pushers(&backend.state) {
        Ok(pushers) => pushers,
        Err(e) => {
            eprintln!("serve-git: {e:#}");
            let _ = request.respond(plain(500, "the volume's pushers cannot be read"));
            return;
        }
    };
    let Some(pusher) = admit::authenticate(&pushers, header(&request, "Authorization")) else {
        let challenge =
            Header::from_bytes(&b"WWW-Authenticate"[..], &b"Basic realm=\"agentfs\""[..])
                .unwrap_or_else(|()| unreachable!("a valid header"));
        let _ = request.respond(plain(401, "authentication required").with_header(challenge));
        return;
    };
    let service = query
        .split('&')
        .find_map(|pair| pair.strip_prefix("service="));
    let method = request.method().clone();
    let result = match (&method, path, service) {
        (Method::Get, "/info/refs", Some("git-upload-pack"))
        | (Method::Post, "/git-upload-pack", _) => match Scratch::fetch(backend) {
            Ok(view) => cgi(
                backend,
                view.path(),
                &backend.fetch,
                request,
                pusher,
                path,
                query,
            ),
            Err(e) => {
                eprintln!("serve-git: {e}");
                request.respond(plain(500, "the volume's refs could not be read"))
            }
        },
        (Method::Get, "/info/refs", Some("git-receive-pack"))
        | (Method::Post, "/git-receive-pack", _) => cgi(
            backend,
            &backend.push.dir,
            &backend.push.config,
            request,
            pusher,
            path,
            query,
        ),
        _ => request.respond(plain(404, "not found")),
    };
    if let Err(e) = result {
        eprintln!("serve-git: {method} {path}: {e}");
    }
}

/// Copies the request body to an unlinked file under the state area, read
/// back from its start: git's stdin.
fn spool(backend: &Backend, request: &mut tiny_http::Request) -> io::Result<(File, u64)> {
    let dir = own_dir(&backend.state, "")?;
    let n = backend.scratch.fetch_add(1, Ordering::Relaxed);
    let path = dir.join(format!("body-{}-{n}", std::process::id()));
    // A leftover of this pid's (a killed earlier process) is no body of
    // this request's: `create_new` refuses it, and a start sweeps it. Made
    // and unlinked under the making lock, so a sweep never meets it named.
    let making = making(&backend.state)?;
    let mut file = OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&path)?;
    let _ = fs::remove_file(&path);
    drop(making);
    let len = io::copy(request.as_reader(), &mut file)?;
    file.rewind()?;
    Ok((file, len))
}

/// Runs `git http-backend` on the repository `dir` with the `-c` settings
/// `config` for one request and streams its answer.
fn cgi(
    backend: &Backend,
    dir: &Path,
    config: &[String],
    mut request: tiny_http::Request,
    pusher: &Pusher,
    path: &str,
    query: &str,
) -> io::Result<()> {
    let (body, len) = match spool(backend, &mut request) {
        Ok(spooled) => spooled,
        Err(e) => {
            eprintln!("serve-git: spooling a request body: {e}");
            return request.respond(plain(500, "the request could not be read"));
        }
    };
    let mut cmd = git_cli::command(&backend.git, dir);
    cmd.env_remove("GIT_DIR");
    for setting in config {
        cmd.arg("-c").arg(setting);
    }
    cmd.arg("http-backend")
        .env("GATEWAY_INTERFACE", "CGI/1.1")
        .env("SERVER_PROTOCOL", "HTTP/1.1")
        .env("REQUEST_METHOD", request.method().as_str())
        .env("PATH_INFO", path)
        .env("QUERY_STRING", query)
        .env("GIT_PROJECT_ROOT", dir)
        .env("GIT_HTTP_EXPORT_ALL", "1")
        .env("REMOTE_USER", &pusher.name)
        .env("CONTENT_LENGTH", len.to_string())
        .stdin(Stdio::from(body))
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit());
    if let Some(addr) = request.remote_addr() {
        cmd.env("REMOTE_ADDR", addr.ip().to_string());
    }
    for h in request.headers() {
        let name = h.field.as_str().as_str();
        if name.eq_ignore_ascii_case("content-type") {
            cmd.env("CONTENT_TYPE", h.value.as_str());
        } else if !["authorization", "proxy-authorization", "content-length"]
            .iter()
            .any(|n| name.eq_ignore_ascii_case(n))
        {
            cmd.env(
                format!("HTTP_{}", name.to_ascii_uppercase().replace('-', "_")),
                h.value.as_str(),
            );
        }
    }
    let mut child = match cmd.spawn() {
        Ok(child) => child,
        Err(e) => {
            eprintln!("serve-git: running git http-backend: {e}");
            return request.respond(plain(500, "git http-backend could not run"));
        }
    };
    let result = answer_cgi(request, &mut child);
    let _ = child.wait();
    result
}

fn answer_cgi(request: tiny_http::Request, child: &mut Child) -> io::Result<()> {
    let Some(stdout) = child.stdout.take() else {
        return request.respond(plain(500, "git http-backend gave no output"));
    };
    let mut stdout = BufReader::new(stdout);
    let head = match read_cgi_head(&mut stdout) {
        Ok(head) => head,
        Err(e) => {
            eprintln!("serve-git: git http-backend: {e}");
            return request.respond(plain(500, "git http-backend failed"));
        }
    };
    let headers = head
        .headers
        .iter()
        .filter_map(|(k, v)| Header::from_bytes(k.as_bytes(), v.as_bytes()).ok())
        .collect();
    request.respond(Response::new(
        StatusCode(head.status),
        headers,
        stdout,
        head.length,
        None,
    ))
}

/// A CGI response's header block.
#[derive(Debug, PartialEq, Eq)]
struct CgiHead {
    status: u16,
    /// Every header but `Status`, `Content-Length` and
    /// `Transfer-Encoding`, which the server writes itself.
    headers: Vec<(String, String)>,
    length: Option<usize>,
}

/// Reads a CGI header block (RFC 3875 §6): lines up to an empty one,
/// `Status: <code> <reason>` setting the status (default 200).
fn read_cgi_head(reader: &mut impl BufRead) -> io::Result<CgiHead> {
    let mut head = CgiHead {
        status: 200,
        headers: Vec::new(),
        length: None,
    };
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line)? == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "no header block before the end of its output",
            ));
        }
        let line = line.trim_end_matches(['\r', '\n']);
        if line.is_empty() {
            return Ok(head);
        }
        let (name, value) = line.split_once(':').ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("bad header line {line:?}"),
            )
        })?;
        let value = value.trim();
        if name.eq_ignore_ascii_case("status") {
            head.status = value
                .split_whitespace()
                .next()
                .and_then(|code| code.parse().ok())
                .ok_or_else(|| {
                    io::Error::new(io::ErrorKind::InvalidData, format!("bad status {value:?}"))
                })?;
        } else if name.eq_ignore_ascii_case("content-length") {
            head.length = value.parse().ok();
        } else if !name.eq_ignore_ascii_case("transfer-encoding") {
            head.headers.push((name.to_owned(), value.to_owned()));
        }
    }
}

/// The `pre-receive` hook (`serve-git admit`), run by `git receive-pack` in
/// the inbox: exit 0 admits the push; 1 refuses it whole, with the reason
/// on stderr, which git relays to the pusher.
pub(crate) fn admit_hook(state: &Path) -> Result<ExitCode> {
    let mut input = String::new();
    io::stdin().read_to_string(&mut input)?;
    Ok(match admit_push(state, &input) {
        Ok(()) => ExitCode::SUCCESS,
        Err(why) => {
            eprintln!("agentfs: push refused: {why}");
            ExitCode::FAILURE
        }
    })
}

/// One line of the hook's input, `<old> <new> <ref>`; `None` for the
/// all-zero id of a created ref's old side or a deleted ref's new side.
#[derive(Debug, PartialEq, Eq)]
struct RefUpdate {
    old: Option<CommitId>,
    new: Option<CommitId>,
    name: String,
}

impl RefUpdate {
    fn parse(line: &str) -> Option<Self> {
        let side = |word: &str| -> Option<Option<CommitId>> {
            if word == ZERO {
                Some(None)
            } else {
                word.parse().ok().map(Some)
            }
        };
        let mut words = line.split_whitespace();
        let old = side(words.next()?)?;
        let new = side(words.next()?)?;
        let name = words.next()?.to_owned();
        words.next().is_none().then_some(Self { old, new, name })
    }
}

/// Judges a whole push (all or nothing; see the module docs).
fn admit_push(state: &Path, input: &str) -> Result<(), String> {
    let user = std::env::var("REMOTE_USER")
        .map_err(|_| "no authenticated pusher (REMOTE_USER is not set)".to_owned())?;
    let pushers = pushers(state).map_err(|e| format!("{e:#}"))?;
    let pusher = pushers
        .iter()
        .find(|p| p.name == user)
        .ok_or_else(|| format!("{user} is not a pusher of this volume"))?;
    let identity = match launcher::found(state) {
        Ok(Ok(identity)) => identity,
        Ok(Err(_)) => return Err(format!("{} holds no tree volume", state.display())),
        Err(e) => return Err(format!("{e:#}")),
    };
    let prefix = Prefix::of(&identity.name);
    let updates = input
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| RefUpdate::parse(l).ok_or_else(|| format!("bad hook input {l:?}")))
        .collect::<Result<Vec<_>, _>>()?;
    let landed = patch_store::read_built(state)
        .map_err(|e| format!("reading the patch queue's row: {e}"))?
        .map(|row| row.value)
        .unwrap_or_default();
    let mut pushed: Option<(Scratch, InboxRepo)> = None;
    for update in &updates {
        let Some(new) = update.new else {
            return Err(format!("deleting {} is not allowed", update.name));
        };
        let Some(number) = update
            .name
            .strip_prefix(prefix.inbox_refs().as_str())
            .and_then(|n| n.parse::<PatchNumber>().ok())
        else {
            return Err(format!(
                "{} is not a ref pushers write: only {}<n>, ten digits from 0000000001",
                update.name,
                prefix.inbox_refs()
            ));
        };
        need(pusher, Right::Offer, &format!("offer patch {number}"))?;
        if landed
            .patches
            .get(&number)
            .is_some_and(|record| matches!(record.verdict, Verdict::Landed { .. }))
        {
            return Err(format!(
                "patch {number} has landed: its number is not used again"
            ));
        }
        let reader = match &pushed {
            Some(reader) => reader,
            None => {
                let scratch = Scratch::pushed(state)?;
                let inbox = InboxRepo::reading(scratch.path(), &prefix);
                pushed.insert((scratch, inbox))
            }
        };
        let patch = reader
            .1
            .read_patch(number, new)
            .map_err(|e| format!("patch {number}: its tip cannot be read as a commit: {e}"))?;
        if let Some(unfit) = &patch.unfit {
            return Err(format!("patch {number}: {}", unfit_reason(unfit)));
        }
        if patch.barrier {
            need(
                pusher,
                Right::Barrier,
                &format!("offer barrier patch {number}"),
            )?;
        }
        // Replacing a barrier, whatever with, removes it; a tip that cannot
        // be read counts as one.
        if let Some(old) = update.old
            && reader
                .1
                .read_patch(number, old)
                .map_or(true, |old: InboxPatch| old.barrier)
        {
            need(
                pusher,
                Right::Barrier,
                &format!("replace barrier patch {number}"),
            )?;
        }
    }
    Ok(())
}

/// `Ok` when `pusher` holds `right`, else why the push is refused.
fn need(pusher: &Pusher, right: Right, what: &str) -> Result<(), String> {
    if pusher.rights.contains(&right) {
        Ok(())
    } else {
        Err(format!(
            "{} may not {what} (the `{}` right is needed)",
            pusher.name,
            right.as_str()
        ))
    }
}

/// Why an unfit tip is refused, in the queue's words (the hold it would
/// get).
fn unfit_reason(unfit: &Unfit) -> String {
    match unfit {
        Unfit::MergeCommit => format!(
            "{}: a patch has one parent",
            HoldReason::MergeCommit.as_str()
        ),
        Unfit::TooLarge { paths } => format!(
            "{}: {paths} paths differ from its parent, more than {}",
            HoldReason::TooLarge.as_str(),
            agentfs_contracts::patches::MAX_PATCH_PATHS
        ),
        Unfit::Unsupported { paths } if paths.is_empty() => format!(
            "{}: a patch has a parent on the root's line",
            HoldReason::Unsupported.as_str()
        ),
        Unfit::Unsupported { paths } => format!(
            "{}: outside the volume's layout: {}",
            HoldReason::Unsupported.as_str(),
            paths.join(", ")
        ),
    }
}

/// The kinds of scratch [`Scratch`] makes under `serve-git/`, and the
/// spooled bodies: each entry is named `<kind>-<pid>-...` by the process
/// that made it, so a start sweeps what dead processes left ([`sweep`]).
const SCRATCH_KINDS: [&str; 3] = ["fetch", "admit", "body"];

/// A bare repository made for one request under `serve-git/`, named
/// `<kind>-<pid>-<random>` and created exclusively, so it is new by
/// construction (never a leftover's), locked as live ([`LIVE_LOCK`]) while
/// it lives and removed when dropped. Its objects are other repositories'
/// through alternates; nothing in it is kept, so it is made with no fsync.
/// A fetch lists the producer's refs from one; a push's admission reads the
/// pushed tip through one.
struct Scratch {
    /// First, so the repository is removed while still locked.
    dir: tempfile::TempDir,
    _live: FileLock,
}

impl Scratch {
    /// A new scratch repository of `kind`, its alternates `alternates`
    /// (absolute) in that order.
    fn make(state: &Path, kind: &str, alternates: &[PathBuf]) -> Result<Self, String> {
        let failed = |e: &dyn std::fmt::Display| format!("a scratch repository: {e}");
        let parent = own_dir(state, "").map_err(|e| failed(&e))?;
        let making = making(state).map_err(|e| failed(&e))?;
        let dir = tempfile::Builder::new()
            .prefix(&format!("{kind}-{}-", std::process::id()))
            .permissions(fs::Permissions::from_mode(0o700))
            .tempdir_in(parent)
            .map_err(|e| failed(&e))?;
        let live = FileLock::open(&dir.path().join(LIVE_LOCK))
            .and_then(|file| FileLock::wait(file, Mode::Exclusive))
            .map_err(|e| failed(&e))?;
        drop(making);
        // A bare repository as git lays one out, written with plain file
        // writes: libgit2 here fsyncs everything it writes, and nothing of
        // this repository is kept.
        let mut text = String::new();
        for alternate in alternates {
            text.push_str(&alternate.to_string_lossy());
            text.push('\n');
        }
        let info = dir.path().join("objects").join("info");
        fs::create_dir_all(&info).map_err(|e| failed(&e))?;
        fs::create_dir(dir.path().join("refs")).map_err(|e| failed(&e))?;
        fs::write(dir.path().join("HEAD"), "ref: refs/heads/main\n").map_err(|e| failed(&e))?;
        fs::write(info.join("alternates"), text).map_err(|e| failed(&e))?;
        Ok(Self { dir, _live: live })
    }

    /// `refs` written as the repository's `packed-refs`, sorted, its one
    /// file of refs.
    fn list(&self, mut refs: Vec<(String, CommitId)>) -> io::Result<()> {
        refs.sort();
        let mut text = String::from("# pack-refs with: peeled fully-peeled sorted \n");
        for (name, tip) in refs {
            text.push_str(&format!("{tip} {name}\n"));
        }
        fs::write(self.path().join("packed-refs"), text)
    }

    fn path(&self) -> &Path {
        self.dir.path()
    }

    /// The repository a push's tips are read through: its alternates are
    /// the push's quarantined objects (`GIT_QUARANTINE_PATH`), the inbox's
    /// objects and `history.git`'s, so [`InboxRepo::read_patch`] reads a tip
    /// git has not kept yet.
    fn pushed(state: &Path) -> Result<Self, String> {
        let mut alternates = Vec::new();
        if let Some(quarantine) = std::env::var_os("GIT_QUARANTINE_PATH")
            .or_else(|| std::env::var_os("GIT_OBJECT_DIRECTORY"))
        {
            let quarantine = PathBuf::from(quarantine);
            alternates.push(if quarantine.is_absolute() {
                quarantine
            } else {
                // receive-pack runs its hooks in the inbox.
                state.join("inbox.git").join(quarantine)
            });
        }
        alternates.push(state.join("inbox.git").join("objects"));
        alternates.push(state.join(HISTORY).join("objects"));
        Self::make(state, "admit", &alternates)
            .map_err(|e| format!("reading the pushed objects: {e}"))
    }

    /// What one fetch request is served from: the refs a producer reads
    /// ([`inbox::producer_refs`]), read now, over the inbox's and
    /// `history.git`'s objects.
    fn fetch(backend: &Backend) -> Result<Self, String> {
        let state = &backend.state;
        let view = Self::make(
            state,
            "fetch",
            &[
                state.join("inbox.git").join("objects"),
                state.join(HISTORY).join("objects"),
            ],
        )?;
        let refs = inbox::producer_refs(state, &backend.prefix)
            .map_err(|e| format!("reading the volume's refs: {e}"))?;
        view.list(
            refs.into_iter()
                .map(|(name, tip)| (name.as_str().to_owned(), tip))
                .collect(),
        )
        .map_err(|e| format!("a scratch repository: {e}"))?;
        Ok(view)
    }
}

/// The lock under `serve-git/` a [`sweep`] holds alone and the making of
/// each scratch entry holds shared ([`making`]): a sweep never meets an
/// entry made but not locked yet.
const SWEEP_LOCK: &str = "sweep.lock";

/// The lock file in each scratch repository, held by the process that made
/// it for as long as it lives: a sweep that can take it knows its maker is
/// gone, in whatever process or container (pid namespace) that ran.
const LIVE_LOCK: &str = "live.lock";

/// The making of a scratch entry, held shared until the entry is locked as
/// live (or, a spooled body, unlinked).
fn making(state: &Path) -> io::Result<FileLock> {
    let dir = own_dir(state, "")?;
    FileLock::wait(FileLock::open(&dir.join(SWEEP_LOCK))?, Mode::Shared)
}

/// Removes each scratch entry under `serve-git/` (a [`SCRATCH_KINDS`]
/// name) whose maker is gone: what a killed request or hook left. Liveness
/// is the entry's [`LIVE_LOCK`], never a process id: a live entry, another
/// `serve-git`'s on the same state area in another container included, is
/// kept. A spooled body lives unlinked, so a named one is a leftover. An
/// entry that cannot be removed is a warning, and the start goes on.
/// Answers how many it removed.
fn sweep(state: &Path) -> usize {
    let warn = |what: &dyn std::fmt::Display, e: &io::Error| {
        eprintln!("serve-git: warning: sweeping {DIR}/: {what}: {e}");
    };
    let alone = own_dir(state, "")
        .and_then(|dir| FileLock::open(&dir.join(SWEEP_LOCK)))
        .and_then(|file| FileLock::wait(file, Mode::Exclusive));
    let _alone = match alone {
        Ok(lock) => lock,
        Err(e) => {
            warn(&SWEEP_LOCK, &e);
            return 0;
        }
    };
    let entries = match fs::read_dir(state.join(DIR)) {
        Ok(entries) => entries,
        Err(e) => {
            warn(&"reading it", &e);
            return 0;
        }
    };
    let mut removed = 0;
    for entry in entries {
        let entry = match entry {
            Ok(entry) => entry,
            Err(e) => {
                warn(&"reading it", &e);
                continue;
            }
        };
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if !name
            .split_once('-')
            .is_some_and(|(kind, _)| SCRATCH_KINDS.contains(&kind))
        {
            continue;
        }
        let path = entry.path();
        let gone = match entry.file_type().map(|kind| kind.is_dir()) {
            Ok(true) => match FileLock::try_take(&path.join(LIVE_LOCK), Mode::Exclusive) {
                Ok(Some(_dead)) => fs::remove_dir_all(&path),
                Ok(None) => continue,
                Err(e) => Err(e),
            },
            Ok(false) => fs::remove_file(&path),
            Err(e) => Err(e),
        };
        match gone {
            Ok(()) => removed += 1,
            Err(e) => warn(&name, &e),
        }
    }
    removed
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cgi_heads_parse() {
        let mut out =
            &b"Status: 403 Forbidden\r\nContent-Type: text/plain\r\nContent-Length: 3\r\n\
                         Expires: never\r\n\r\nno\n"[..];
        assert_eq!(
            read_cgi_head(&mut out).unwrap(),
            CgiHead {
                status: 403,
                headers: vec![
                    ("Content-Type".into(), "text/plain".into()),
                    ("Expires".into(), "never".into()),
                ],
                length: Some(3),
            }
        );
        assert_eq!(out, b"no\n");
        let mut out = &b"Content-Type: x\n\nbody"[..];
        assert_eq!(read_cgi_head(&mut out).unwrap().status, 200);
        assert!(read_cgi_head(&mut &b"Content-Type: x\r\n"[..]).is_err());
        assert!(read_cgi_head(&mut &b"Status: soon\r\n\r\n"[..]).is_err());
    }

    /// A fetch hides only its scratch repository's `HEAD` and takes no
    /// push; a push runs agentfs's hooks and no upload-pack.
    #[test]
    fn a_fetch_hides_head_and_takes_no_push() {
        let hide: Vec<String> = fetch_config()
            .iter()
            .filter_map(|c| c.strip_prefix("transfer.hideRefs="))
            .map(str::to_owned)
            .collect();
        assert_eq!(hide, ["HEAD"]);
        assert!(fetch_config().contains(&"http.receivepack=false".to_owned()));
        let push = push_config(Path::new("/h"));
        assert!(push.contains(&"core.hooksPath=/h".to_owned()));
        assert!(push.contains(&"http.uploadpack=false".to_owned()));
    }

    #[test]
    fn hook_input_parses() {
        let tip = "1".repeat(40);
        let created = RefUpdate::parse(&format!("{ZERO} {tip} refs/x")).unwrap();
        assert_eq!(created.old, None);
        assert_eq!(created.new, Some(tip.parse().unwrap()));
        assert_eq!(created.name, "refs/x");
        let deleted = RefUpdate::parse(&format!("{tip} {ZERO} refs/x")).unwrap();
        assert_eq!(deleted.new, None);
        assert!(RefUpdate::parse(&format!("{tip} {tip}")).is_none());
        assert!(RefUpdate::parse(&format!("{tip} {tip} refs/x extra")).is_none());
        assert!(RefUpdate::parse("nothex nothex refs/x").is_none());
    }

    /// A start sweeps only the scratch entries it can lock: a live scratch
    /// repository is kept whatever pid its name carries (this process's
    /// own here, as two servers in two containers, each PID 1, would
    /// share); a dead one's and a leftover body are removed, whatever pid
    /// theirs carry (1 is alive here).
    #[test]
    fn the_sweep_keeps_what_is_alive() {
        let state = tempfile::tempdir().unwrap();
        let live = Scratch::make(state.path(), "fetch", &[]).unwrap();
        let dir = state.path().join(DIR);
        let dead = dir.join("admit-1-dead");
        fs::create_dir_all(dead.join("objects")).unwrap();
        let body = dir.join(format!("body-{}-7", std::process::id()));
        fs::write(&body, "x").unwrap();
        fs::write(dir.join("unrelated"), "kept").unwrap();
        assert_eq!(sweep(state.path()), 2);
        assert!(live.path().join("HEAD").exists());
        assert!(!dead.exists());
        assert!(!body.exists());
        assert!(dir.join("unrelated").exists());
        drop(live);
        assert_eq!(sweep(state.path()), 0);
    }

    #[test]
    fn shell_quoting() {
        assert_eq!(sh_quote("/a b"), "'/a b'");
        assert_eq!(sh_quote("it's"), r"'it'\''s'");
    }
}
