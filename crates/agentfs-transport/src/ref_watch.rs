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
//! (docs/helm.md, "The git server"). Any other answer than a list or a
//! `304` (a `404` from a forge, an `ssh://` or local remote) is
//! [`WatchError::Unsupported`]: such a remote offers no watch. The login is
//! the remote's own (`agentfsCredentials`), sent only over `https://`;
//! its certificate is checked against `agentfsCAInfo`, else the system's
//! roots; its proxy is the remote's (`remote.<name>.proxy`). The watch is
//! level-triggered: each request carries the last list's tag, so a change
//! the server missed is answered by the next request.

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
    /// watch's URL with no list (`404`, `405`, `501`).
    #[error("the remote offers no ref watch")]
    Unsupported,
    /// The request failed: the connection, TLS, the login refused, a
    /// server error. The caller asks again after a backoff.
    #[error("{0}")]
    Failed(String),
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
        let roots = roots(spec)?;
        let tls = ureq::tls::TlsConfig::builder()
            .provider(ureq::tls::TlsProvider::Rustls)
            .root_certs(ureq::tls::RootCerts::Specific(Arc::new(roots)))
            .unversioned_rustls_crypto_provider(Arc::new(rustls::crypto::ring::default_provider()))
            .build();
        let proxy = match &spec.proxy {
            Some(proxy) if crate::proxy::git_uses_proxy(remote) => Some(
                ureq::Proxy::new(&proxy.url)
                    .map_err(|e| WatchError::Failed(format!("{}: {e}", proxy.key)))?,
            ),
            _ => None,
        };
        let agent = ureq::Agent::config_builder()
            .http_status_as_error(false)
            .tls_config(tls)
            .proxy(proxy)
            .timeout_global(Some(MAX_WAIT + SLACK))
            .build()
            .new_agent();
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
            404 | 405 | 501 => Err(WatchError::Unsupported),
            401 | 403 => Err(failed(&format!("the login was refused ({status})"))),
            _ => Err(failed(&format!("answered {status}"))),
        }
    }
}

/// The roots a remote's certificate is checked against: `agentfsCAInfo`'s
/// certificates, else the system's.
fn roots(spec: &RemoteSpec) -> Result<Vec<ureq::tls::Certificate<'static>>, WatchError> {
    if let Some(ca) = &spec.files.ca_info {
        let unreadable =
            |why: String| WatchError::Failed(format!("agentfsCAInfo {}: {why}", ca.display()));
        let pem = std::fs::read(ca).map_err(|e| unreadable(e.to_string()))?;
        let certs: Vec<_> = ureq::tls::parse_pem(&pem)
            .filter_map(|item| match item {
                Ok(ureq::tls::PemItem::Certificate(cert)) => Some(cert),
                _ => None,
            })
            .collect();
        if certs.is_empty() {
            return Err(unreadable("no certificate".into()));
        }
        return Ok(certs);
    }
    let found = rustls_native_certs::load_native_certs();
    Ok(found
        .certs
        .into_iter()
        .map(|der| ureq::tls::Certificate::from_der(der.as_ref()).to_owned())
        .collect())
}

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
