//! A remote's ref watch (docs/remotes.md, "Ref watch"): one HTTP request
//! that answers the remote's ref list once it differs from the list the
//! caller last saw, or, held by the server, when the refs change. Git's
//! smart HTTP has no way to wait for a ref change, so the watch is two
//! HTTP standards on a URL of its own: `If-None-Match` (RFC 9110) with
//! the last list's `ETag`, and `Prefer: wait=<s>` (RFC 7240), which asks
//! the server to hold the request until the list differs or the wait ends
//! (`304 Not Modified`).
//!
//! A remote at `https://host/<path>` serves its watch at
//! `https://host/watch/<path>` ([`watch_url`]); the chart's git server does
//! (docs/helm.md, "The git server"). A `404` is [`WatchError::Absent`]:
//! the repository is not there yet, or a forge serves no watch, which the
//! caller cannot tell apart, so it asks again later. A `405` or `501`, an
//! `ssh://` or local remote, is [`WatchError::Unsupported`]: such a
//! remote offers no watch. A `503` or `429` is [`WatchError::Busy`], with
//! its `Retry-After` in seconds, at most [`MAX_RETRY_AFTER`]. A redirect is never followed (the login would
//! go to another URL), and an `https://` watch never leaves `https`. The login is
//! the remote's own (`agentfsCredentials`), sent only over `https://`;
//! its certificate is checked against `agentfsCAInfo`, else the system's
//! roots, by OpenSSL through the crate's `https` feature (without it an
//! `https://` watch is [`WatchError::NoTls`]); its proxy is the remote's
//! (`remote.<name>.proxy`, else `http.proxy`): as for every remote
//! (`proxy`), proxy environment variables are never read. The watch is
//! level-triggered: each request carries the last list's tag, so a change
//! the server missed is answered by the next request.

#[cfg(feature = "https")]
use std::sync::Arc;
use std::time::Duration;

use agentfs_contracts::replication::RemoteSpec;

use crate::credentials::CredentialFile;
use crate::remote_url::{self, Transport};

/// The longest wait a request asks for: under nginx's 300 s proxy timeout,
/// so a held request is answered by the server, never cut by its front.
pub const MAX_WAIT: Duration = Duration::from_secs(240);

/// How much longer than its wait a request may take before it is given up:
/// the connection and the answer's transfer.
const SLACK: Duration = Duration::from_secs(30);

/// One remote's ref watch, bound.
pub struct RefWatch {
    url: String,
    agent: ureq::Agent,
    login: Option<CredentialFile>,
}

/// What one request of the watch answered.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Watched {
    /// The list differs from the tag sent (or none was sent): each ref, by
    /// name, with its object id, and the list's tag.
    Changed { etag: String, refs: Vec<RefLine> },
    /// The list was the tag's for the whole wait.
    Unchanged,
}

/// One line of the list: a ref's object id and name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RefLine {
    pub oid: String,
    pub name: String,
}

/// Why the watch gave no list.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum WatchError {
    /// The remote offers no ref watch: not `http(s)://`, or it answered the
    /// watch's URL with `405` or `501`.
    #[error("the remote offers no ref watch")]
    Unsupported,
    /// The watch's URL answered `404`: no repository there yet (the git
    /// server makes it at the claim's first push), or a forge with no
    /// watch. The caller asks again after a backoff.
    #[error("the remote's watch answered 404 (no repository there yet, or no watch)")]
    Absent,
    /// An `https://` remote, and this build has no TLS for the watch (the
    /// crate's `https` feature).
    #[error("this build has no TLS for the ref watch (its `https` feature)")]
    NoTls,
    /// The server is busy: `503` or `429`, with the wait its `Retry-After`
    /// asks in seconds, at most [`MAX_RETRY_AFTER`] (none for a missing or
    /// unreadable header, or an HTTP date). The caller asks again after
    /// that wait, else after its backoff.
    #[error("the remote's watch is busy ({status}){}", match retry_after {
        Some(wait) => format!(", retry after {}s", wait.as_secs()),
        None => String::new(),
    })]
    Busy {
        status: u16,
        retry_after: Option<Duration>,
    },
    /// The request failed: the connection, TLS, the login refused, a
    /// server error. The caller asks again after a backoff.
    #[error("{0}")]
    Failed(String),
}

/// The longest `Retry-After` a busy answer is honoured for: a longer one
/// waits this long.
pub const MAX_RETRY_AFTER: Duration = Duration::from_secs(60);

/// A `Retry-After` header's wait in seconds (RFC 9110), at most
/// [`MAX_RETRY_AFTER`]; none for an HTTP date or anything unreadable.
fn retry_after(value: Option<&str>) -> Option<Duration> {
    let seconds: u64 = value?.trim().parse().ok()?;
    Some(Duration::from_secs(seconds).min(MAX_RETRY_AFTER))
}

/// The watch's URL of the remote at `url`: `/watch` before its path, its
/// userinfo dropped; none for any URL but `http(s)://`.
pub fn watch_url(url: &str) -> Option<String> {
    if !matches!(
        remote_url::transport(url),
        Transport::Http | Transport::Https
    ) {
        return None;
    }
    let bare = remote_url::without_userinfo(url);
    let (scheme, rest) = bare.split_once("://")?;
    let slash = rest.find('/').unwrap_or(rest.len());
    let (authority, path) = rest.split_at(slash);
    let path = path.trim_start_matches('/');
    Some(format!("{scheme}://{authority}/watch/{path}"))
}

impl RefWatch {
    /// The watch of `spec`'s remote.
    ///
    /// # Errors
    ///
    /// [`WatchError::Unsupported`] for a remote that is not `http(s)://`;
    /// [`WatchError::Failed`] for a login over `http://`, an unreadable
    /// `agentfsCAInfo`, or a proxy that cannot be read.
    pub fn bind(spec: &RemoteSpec) -> Result<Self, WatchError> {
        let remote = spec.push_url.as_str();
        let url = watch_url(remote).ok_or(WatchError::Unsupported)?;
        let https = remote_url::transport(remote) == Transport::Https;
        let login = spec
            .files
            .credentials
            .as_ref()
            .map(|path| CredentialFile::new(path, remote));
        if login.is_some() && !https {
            return Err(WatchError::Failed(
                "a login is never sent over http://; use https://".into(),
            ));
        }
        let proxy = match &spec.proxy {
            Some(proxy) if crate::proxy::git_uses_proxy(remote) => Some(
                ureq::Proxy::new(&proxy.url)
                    .map_err(|e| WatchError::Failed(format!("{}: {e}", proxy.key)))?,
            ),
            _ => None,
        };
        let mut config = ureq::Agent::config_builder()
            .http_status_as_error(false)
            .proxy(proxy)
            .max_redirects(0)
            .https_only(https)
            .timeout_global(Some(MAX_WAIT + SLACK));
        if https {
            config = with_tls(config, spec)?;
        }
        let agent = config.build().new_agent();
        Ok(Self { url, agent, login })
    }

    /// The watch's URL, with no login.
    pub fn url(&self) -> &str {
        &self.url
    }

    /// One request: the list if it differs from `etag` (always, with
    /// none), else held by the server for up to `wait` (at most
    /// [`MAX_WAIT`]) until it differs, then [`Watched::Unchanged`].
    ///
    /// # Errors
    ///
    /// [`WatchError`].
    pub fn wait(&self, etag: Option<&str>, wait: Duration) -> Result<Watched, WatchError> {
        let failed = |e: &dyn std::fmt::Display| WatchError::Failed(format!("{}: {e}", self.url));
        let wait = wait.min(MAX_WAIT);
        let mut request = self
            .agent
            .get(&self.url)
            .header("Prefer", format!("wait={}", wait.as_secs()));
        if let Some(etag) = etag {
            request = request.header("If-None-Match", etag);
        }
        if let Some(login) = &self.login {
            let credential = login
                .credential_for(&self.url, None)
                .map_err(|e| failed(&e))?;
            request = request.header("Authorization", basic(&credential));
        }
        let mut response = request.call().map_err(|e| failed(&e))?;
        let status = response.status().as_u16();
        match status {
            200 => {
                let etag = response
                    .headers()
                    .get("etag")
                    .and_then(|v| v.to_str().ok())
                    .map(str::to_owned)
                    .ok_or_else(|| failed(&"the answer has no ETag"))?;
                let body = response
                    .body_mut()
                    .read_to_string()
                    .map_err(|e| failed(&e))?;
                Ok(Watched::Changed {
                    etag,
                    refs: parse(&body),
                })
            }
            304 => Ok(Watched::Unchanged),
            404 => Err(WatchError::Absent),
            429 | 503 => Err(WatchError::Busy {
                status,
                retry_after: retry_after(
                    response
                        .headers()
                        .get("retry-after")
                        .and_then(|v| v.to_str().ok()),
                ),
            }),
            405 | 501 => Err(WatchError::Unsupported),
            401 | 403 => Err(failed(&format!("the login was refused ({status})"))),
            _ => Err(failed(&format!("answered {status}"))),
        }
    }
}

/// OpenSSL, checking a remote's certificate against `agentfsCAInfo`'s
/// certificates, else the system's roots.
#[cfg(feature = "https")]
fn with_tls(config: Config, spec: &RemoteSpec) -> Result<Config, WatchError> {
    use ureq::tls::{PemItem, RootCerts, TlsConfig, TlsProvider, parse_pem};
    let roots = match &spec.files.ca_info {
        Some(ca) => {
            let unreadable =
                |why: String| WatchError::Failed(format!("agentfsCAInfo {}: {why}", ca.display()));
            let pem = std::fs::read(ca).map_err(|e| unreadable(e.to_string()))?;
            let certs: Vec<_> = parse_pem(&pem)
                .filter_map(|item| match item {
                    Ok(PemItem::Certificate(cert)) => Some(cert),
                    _ => None,
                })
                .collect();
            if certs.is_empty() {
                return Err(unreadable("no certificate".into()));
            }
            RootCerts::Specific(Arc::new(certs))
        }
        None => RootCerts::PlatformVerifier,
    };
    Ok(config.tls_config(
        TlsConfig::builder()
            .provider(TlsProvider::NativeTls)
            .root_certs(roots)
            .build(),
    ))
}

/// No TLS in this build: an `https://` remote's watch is not built.
#[cfg(not(feature = "https"))]
fn with_tls(_config: Config, _spec: &RemoteSpec) -> Result<Config, WatchError> {
    Err(WatchError::NoTls)
}

/// The agent's settings, as built.
type Config = ureq::config::ConfigBuilder<ureq::typestate::AgentScope>;

/// `Authorization: Basic` for `credential`.
fn basic(credential: &crate::credentials::Credential) -> String {
    use base64::Engine as _;
    format!(
        "Basic {}",
        base64::engine::general_purpose::STANDARD
            .encode(format!("{}:{}", credential.username, credential.password))
    )
}

/// The list's lines, `<oid> <ref>` each; any other line is skipped.
fn parse(body: &str) -> Vec<RefLine> {
    body.lines()
        .filter_map(|line| {
            let (oid, name) = line.split_once(' ')?;
            Some(RefLine {
                oid: oid.to_owned(),
                name: name.to_owned(),
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_watch_is_at_watch_before_the_remotes_path() {
        for (url, want) in [
            (
                "https://git.example:8443/git/east/1234.git",
                Some("https://git.example:8443/watch/git/east/1234.git"),
            ),
            (
                "https://user:pw@git.example/inbox/east/1234.git",
                Some("https://git.example/watch/inbox/east/1234.git"),
            ),
            ("http://git.example", Some("http://git.example/watch/")),
            ("ssh://git@git.example/x.git", None),
            ("git@git.example:x.git", None),
            ("/srv/git/x.git", None),
        ] {
            assert_eq!(watch_url(url).as_deref(), want, "{url}");
        }
    }

    /// A server that answers each connection with the next of `answers`,
    /// and hands back each request's head.
    fn server(answers: Vec<&'static str>) -> (String, std::sync::mpsc::Receiver<String>) {
        use std::io::{BufRead as _, Write as _};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/git/east/v.git", listener.local_addr().unwrap());
        let (heads, received) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            for answer in answers {
                let (stream, _) = listener.accept().unwrap();
                let mut reader = std::io::BufReader::new(stream.try_clone().unwrap());
                let mut head = String::new();
                loop {
                    let mut line = String::new();
                    reader.read_line(&mut line).unwrap();
                    if line == "\r\n" || line.is_empty() {
                        break;
                    }
                    head.push_str(&line);
                }
                heads.send(head).unwrap();
                (&stream).write_all(answer.as_bytes()).unwrap();
            }
        });
        (url, received)
    }

    fn spec(url: &str) -> RemoteSpec {
        RemoteSpec {
            name: agentfs_contracts::name::RemoteName::parse("home").unwrap(),
            push_url: url.to_owned(),
            published: None,
            branch: None,
            push_interval: None,
            max_blob: None,
            max_push: None,
            files: agentfs_contracts::replication::CredentialFiles::default(),
            proxy: None,
        }
    }

    /// The first request carries no tag and gets the list; the next carries
    /// its tag and the wait, and gets `304`; a `404` is a watch not there
    /// yet; a `405` is no watch.
    #[test]
    fn a_watch_sends_its_tag_and_reads_the_answer() {
        let list = "HTTP/1.1 200 OK\r\nETag: \"t1\"\r\nContent-Length: 15\r\nConnection: close\r\n\r\naaaa refs/x/1\nb";
        let (url, heads) = server(vec![
            list,
            "HTTP/1.1 304 Not Modified\r\nETag: \"t1\"\r\nConnection: close\r\n\r\n",
            "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            "HTTP/1.1 405 Method Not Allowed\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
        ]);
        let watch = RefWatch::bind(&spec(&url)).unwrap();
        assert!(watch.url().contains("/watch/git/east/v.git"));
        assert_eq!(
            watch.wait(None, Duration::from_secs(5)).unwrap(),
            Watched::Changed {
                etag: "\"t1\"".into(),
                refs: vec![RefLine {
                    oid: "aaaa".into(),
                    name: "refs/x/1".into()
                }],
            }
        );
        let first = heads.recv().unwrap();
        assert!(first.starts_with("GET /watch/git/east/v.git "), "{first}");
        assert!(
            !first.to_ascii_lowercase().contains("if-none-match"),
            "{first}"
        );
        assert_eq!(
            watch.wait(Some("\"t1\""), MAX_WAIT * 2).unwrap(),
            Watched::Unchanged
        );
        let second = heads.recv().unwrap().to_ascii_lowercase();
        assert!(second.contains("if-none-match: \"t1\""), "{second}");
        assert!(second.contains("prefer: wait=240"), "{second}");
        assert_eq!(
            watch.wait(None, Duration::from_secs(5)),
            Err(WatchError::Absent)
        );
        assert_eq!(
            watch.wait(None, Duration::from_secs(5)),
            Err(WatchError::Unsupported)
        );
    }

    /// A redirect is a failure, never followed: the request (and a login)
    /// never goes to the URL it names.
    #[test]
    fn a_redirect_is_never_followed() {
        let list = "HTTP/1.1 200 OK\r\nETag: \"t1\"\r\nContent-Length: 14\r\nConnection: close\r\n\r\naaaa refs/x/1\n";
        let (url, heads) = server(vec![
            "HTTP/1.1 302 Found\r\nLocation: /elsewhere\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            list,
        ]);
        let watch = RefWatch::bind(&spec(&url)).unwrap();
        assert!(matches!(
            watch.wait(None, Duration::from_secs(5)),
            Err(WatchError::Failed(why)) if why.contains("302")
        ));
        assert!(heads.recv().unwrap().starts_with("GET /watch/"));
        assert!(
            heads.recv_timeout(Duration::from_millis(500)).is_err(),
            "the redirect was followed"
        );
    }

    /// A `503` or `429` is busy, with its `Retry-After` in seconds, at most
    /// a minute; an HTTP date or no header gives none.
    /// Mutation: read a `503` as `Failed` → red.
    #[test]
    fn a_busy_watch_carries_its_retry_after() {
        let (url, _heads) = server(vec![
            "HTTP/1.1 503 Service Unavailable\r\nRetry-After: 7\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            "HTTP/1.1 429 Too Many Requests\r\nRetry-After: 3600\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            "HTTP/1.1 503 Service Unavailable\r\nRetry-After: Wed, 21 Oct 2026 07:28:00 GMT\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            "HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
        ]);
        let watch = RefWatch::bind(&spec(&url)).unwrap();
        let wait = || watch.wait(None, Duration::from_secs(5));
        assert_eq!(
            wait(),
            Err(WatchError::Busy {
                status: 503,
                retry_after: Some(Duration::from_secs(7))
            })
        );
        assert_eq!(
            wait(),
            Err(WatchError::Busy {
                status: 429,
                retry_after: Some(MAX_RETRY_AFTER)
            })
        );
        for _ in 0..2 {
            assert_eq!(
                wait(),
                Err(WatchError::Busy {
                    status: 503,
                    retry_after: None
                })
            );
        }
    }

    #[test]
    fn a_login_is_never_sent_over_http() {
        let mut spec = spec("http://git.example/git/east/v.git");
        spec.files.credentials = Some("/nonexistent".into());
        assert!(matches!(RefWatch::bind(&spec), Err(WatchError::Failed(_))));
        assert!(matches!(
            RefWatch::bind(&super::tests::spec("ssh://git.example/x.git")),
            Err(WatchError::Unsupported)
        ));
    }

    #[test]
    fn the_list_is_read_line_by_line() {
        assert_eq!(
            parse("aaaa refs/a\nbad\nbbbb refs/b\n"),
            vec![
                RefLine {
                    oid: "aaaa".into(),
                    name: "refs/a".into()
                },
                RefLine {
                    oid: "bbbb".into(),
                    name: "refs/b".into()
                },
            ]
        );
    }
}
