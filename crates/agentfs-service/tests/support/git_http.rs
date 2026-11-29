//! A test-only smart HTTP git server: `git http-backend` behind `tiny_http`,
//! as `agentfs serve-git` runs it, over one directory of bare repositories.
//! Every request is logged; a hook may stall `git-receive-pack` or run
//! something just before it (a ref moved between the advertisement and the
//! update).

use std::io::{BufRead, BufReader, Read};
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::time::Duration;

use tiny_http::{Header, Method, Response, Server, StatusCode};

/// One logged request: its method and path, `?` and query included.
pub type Logged = (String, String);

type Hook = Box<dyn FnMut() + Send>;

#[derive(Default)]
struct Hooks {
    /// Runs once before the next `git-receive-pack`.
    before_receive_pack: Option<Hook>,
    /// While set, every `git-receive-pack` waits.
    stalled: bool,
    /// How many `git-receive-pack`s are waiting in the stall now.
    waiting: usize,
}

struct Shared {
    log: Mutex<Vec<Logged>>,
    hooks: Mutex<Hooks>,
    /// Notified at a release and when a `git-receive-pack` begins waiting.
    changed: Condvar,
}

/// The running server. Dropping it stops taking requests and releases a
/// stall.
pub struct GitHttp {
    server: Arc<Server>,
    shared: Arc<Shared>,
    port: u16,
}

impl GitHttp {
    /// Serves every bare repository under `root` at `http://127.0.0.1:<port>/<name>`.
    pub fn serve(root: &Path) -> Self {
        let server = Arc::new(Server::http("127.0.0.1:0").expect("binds"));
        let port = server.server_addr().to_ip().expect("an IP address").port();
        let shared = Arc::new(Shared {
            log: Mutex::new(Vec::new()),
            hooks: Mutex::new(Hooks::default()),
            changed: Condvar::new(),
        });
        let accepting = Arc::clone(&server);
        let handling = Arc::clone(&shared);
        let project = root.to_path_buf();
        std::thread::spawn(move || {
            for request in accepting.incoming_requests() {
                let shared = Arc::clone(&handling);
                let project = project.clone();
                std::thread::spawn(move || handle(&shared, &project, request));
            }
        });
        Self {
            server,
            shared,
            port,
        }
    }

    /// The URL of the repository `name` under the root.
    pub fn url(&self, name: &str) -> String {
        format!("http://127.0.0.1:{}/{name}", self.port)
    }

    /// Every request so far.
    pub fn log(&self) -> Vec<Logged> {
        self.shared
            .log
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// How many connections a push opened so far: its `info/refs` requests
    /// for `git-receive-pack`.
    pub fn push_connections(&self) -> usize {
        self.log()
            .iter()
            .filter(|(method, path)| method == "GET" && path.contains("service=git-receive-pack"))
            .count()
    }

    /// `hook` runs once, just before the next `git-receive-pack` is served.
    pub fn before_receive_pack(&self, hook: impl FnMut() + Send + 'static) {
        self.hooks().before_receive_pack = Some(Box::new(hook));
    }

    /// Every `git-receive-pack` waits from now until [`GitHttp::release`].
    pub fn stall_receive_pack(&self) {
        self.hooks().stalled = true;
    }

    /// Returns once a `git-receive-pack` waits in the stall; panics after
    /// `at_most`.
    pub fn wait_stalled(&self, at_most: Duration) {
        let (hooks, timeout) = self
            .shared
            .changed
            .wait_timeout_while(self.hooks(), at_most, |hooks| hooks.waiting == 0)
            .unwrap_or_else(PoisonError::into_inner);
        assert!(
            hooks.waiting > 0 && !timeout.timed_out(),
            "no receive-pack stalled within {at_most:?}"
        );
    }

    pub fn release(&self) {
        self.hooks().stalled = false;
        self.shared.changed.notify_all();
    }

    fn hooks(&self) -> std::sync::MutexGuard<'_, Hooks> {
        self.shared
            .hooks
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }
}

impl Drop for GitHttp {
    fn drop(&mut self) {
        self.release();
        self.server.unblock();
    }
}

fn handle(shared: &Shared, root: &Path, mut request: tiny_http::Request) {
    let url = request.url().to_owned();
    let method = request.method().clone();
    shared
        .log
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .push((method.as_str().to_owned(), url.clone()));
    let (path, query) = url.split_once('?').unwrap_or((url.as_str(), ""));
    if method == Method::Post && path.ends_with("/git-receive-pack") {
        let hook = {
            let mut hooks = shared.hooks.lock().unwrap_or_else(PoisonError::into_inner);
            if hooks.stalled {
                hooks.waiting += 1;
                shared.changed.notify_all();
                while hooks.stalled {
                    hooks = shared
                        .changed
                        .wait(hooks)
                        .unwrap_or_else(PoisonError::into_inner);
                }
                hooks.waiting -= 1;
            }
            hooks.before_receive_pack.take()
        };
        if let Some(mut hook) = hook {
            hook();
        }
    }
    let mut body = Vec::new();
    if request.as_reader().read_to_end(&mut body).is_err() {
        return;
    }
    let mut cmd = Command::new("git");
    cmd.arg("-c")
        .arg("http.receivepack=true")
        .arg("http-backend")
        .env("GATEWAY_INTERFACE", "CGI/1.1")
        .env("SERVER_PROTOCOL", "HTTP/1.1")
        .env("REQUEST_METHOD", method.as_str())
        .env("PATH_INFO", path)
        .env("QUERY_STRING", query)
        .env("GIT_PROJECT_ROOT", root)
        .env("GIT_HTTP_EXPORT_ALL", "1")
        .env("REMOTE_USER", "test")
        .env("CONTENT_LENGTH", body.len().to_string())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    for h in request.headers() {
        let name = h.field.as_str().as_str();
        if name.eq_ignore_ascii_case("content-type") {
            cmd.env("CONTENT_TYPE", h.value.as_str());
        } else if name.eq_ignore_ascii_case("git-protocol") {
            cmd.env("GIT_PROTOCOL", h.value.as_str());
        } else if name.eq_ignore_ascii_case("content-encoding") {
            cmd.env("HTTP_CONTENT_ENCODING", h.value.as_str());
        }
    }
    let Ok(mut child) = cmd.spawn() else {
        let _ = request.respond(Response::empty(500));
        return;
    };
    let mut stdin = child.stdin.take().expect("piped");
    std::thread::spawn(move || {
        let _ = std::io::Write::write_all(&mut stdin, &body);
    });
    let stdout = child.stdout.take().expect("piped");
    let mut reader = BufReader::new(stdout);
    let mut status = 200;
    let mut headers = Vec::new();
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line).unwrap_or(0) == 0 {
            break;
        }
        let line = line.trim_end_matches(['\r', '\n']);
        if line.is_empty() {
            break;
        }
        let Some((name, value)) = line.split_once(':') else {
            continue;
        };
        let value = value.trim();
        if name.eq_ignore_ascii_case("status") {
            status = value
                .split_whitespace()
                .next()
                .and_then(|code| code.parse().ok())
                .unwrap_or(500);
        } else if !name.eq_ignore_ascii_case("content-length")
            && !name.eq_ignore_ascii_case("transfer-encoding")
        {
            headers.extend(Header::from_bytes(name.as_bytes(), value.as_bytes()).ok());
        }
    }
    let mut rest = Vec::new();
    let _ = reader.read_to_end(&mut rest);
    let _ = child.wait();
    let mut response = Response::from_data(rest).with_status_code(StatusCode(status));
    for header in headers {
        response.add_header(header);
    }
    let _ = request.respond(response);
}
