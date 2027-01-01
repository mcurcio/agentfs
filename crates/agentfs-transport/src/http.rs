//! The one HTTP client for what a remote's host serves beside git
//! (`ref_watch`, `github`), by the rules of the remote itself: its proxy
//! (`remote.<name>.proxy`, else `http.proxy`, never an environment
//! variable), its `agentfsCAInfo` else the system's roots, and no redirect
//! followed, which would take the login to another URL.

#[cfg(feature = "https")]
use std::sync::Arc;
use std::time::Duration;

use agentfs_contracts::replication::RemoteSpec;

use crate::remote_url::{self, Transport};

/// Why no client was made.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub(crate) enum AgentError {
    /// An `https://` remote, and this build has no TLS.
    #[cfg_attr(
        feature = "https",
        expect(dead_code, reason = "made only by a build with no TLS")
    )]
    #[error("this build has no TLS (its `https` feature)")]
    NoTls,
    #[error("{0}")]
    Unusable(String),
}

/// A client for `spec`'s host, each of its requests over in `timeout`. An
/// `https://` remote's never leaves `https`.
pub(crate) fn agent(spec: &RemoteSpec, timeout: Duration) -> Result<ureq::Agent, AgentError> {
    let remote = spec.push_url.as_str();
    let https = remote_url::transport(remote) == Transport::Https;
    let proxy = match &spec.proxy {
        Some(proxy) if crate::proxy::git_uses_proxy(remote) => Some(
            ureq::Proxy::new(&proxy.url)
                .map_err(|e| AgentError::Unusable(format!("{}: {e}", proxy.key)))?,
        ),
        _ => None,
    };
    let mut config = ureq::Agent::config_builder()
        .http_status_as_error(false)
        .proxy(proxy)
        .max_redirects(0)
        .https_only(https)
        .timeout_global(Some(timeout));
    if https {
        config = with_tls(config, spec)?;
    }
    Ok(config.build().new_agent())
}

/// OpenSSL, checking a remote's certificate against `agentfsCAInfo`'s
/// certificates, else the system's roots.
#[cfg(feature = "https")]
fn with_tls(config: Config, spec: &RemoteSpec) -> Result<Config, AgentError> {
    use ureq::tls::{PemItem, RootCerts, TlsConfig, TlsProvider, parse_pem};
    let roots = match &spec.files.ca_info {
        Some(ca) => {
            let unreadable = |why: String| {
                AgentError::Unusable(format!("agentfsCAInfo {}: {why}", ca.display()))
            };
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

/// No TLS in this build: an `https://` remote's client is not built.
#[cfg(not(feature = "https"))]
fn with_tls(_config: Config, _spec: &RemoteSpec) -> Result<Config, AgentError> {
    Err(AgentError::NoTls)
}

/// The client's settings, as built.
type Config = ureq::config::ConfigBuilder<ureq::typestate::AgentScope>;
