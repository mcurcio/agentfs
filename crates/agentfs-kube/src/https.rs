//! One HTTPS request at a time to a server inside the cluster
//! (docs/library/kubernetes.md, "The Kubernetes client"): its certificate checked against a CA file read at
//! each request, no proxy, a connection of its own, and a timeout. The
//! Kubernetes API and the chart's git server are reached through it.

use std::path::Path;

/// Why a request got no answer its caller can act on: the server
/// unreachable, its certificate refused, or (as its caller judges an
/// answer) a server error.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct Unreached(pub String);

/// The rustls client settings trusting only the certificates in `ca`
/// (PEM), read now: a rotated CA is read by the next request.
///
/// # Errors
///
/// [`Unreached`] naming the file when it is missing or holds no
/// certificate.
pub fn tls_trusting(ca: &Path) -> Result<rustls::ClientConfig, Unreached> {
    use rustls_pki_types::pem::PemObject as _;
    let unreadable = |why: String| Unreached(format!("the CA file {}: {why}", ca.display()));
    let pem = std::fs::read(ca).map_err(|e| unreadable(e.to_string()))?;
    let mut roots = rustls::RootCertStore::empty();
    for cert in rustls_pki_types::CertificateDer::pem_slice_iter(&pem) {
        let cert = cert.map_err(|e| unreadable(e.to_string()))?;
        roots.add(cert).map_err(|e| unreadable(e.to_string()))?;
    }
    if roots.is_empty() {
        return Err(unreadable("no certificate".into()));
    }
    rustls::ClientConfig::builder_with_provider(std::sync::Arc::new(
        rustls::crypto::ring::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .map_err(|e| unreadable(e.to_string()))
    .map(|b| b.with_root_certificates(roots).with_no_client_auth())
}

/// How long one HTTPS request may take, connection included.
pub const REQUEST_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

/// One HTTPS request to `url`, its certificate checked against [`tls_trusting`]`(ca)`,
/// through no proxy (the servers it is for are inside the cluster), on a connection of its own: the answer's status and body.
///
/// # Errors
///
/// [`Unreached`]: the CA file, the connection, TLS, or no answer within
/// [`REQUEST_TIMEOUT`].
pub async fn https_request(
    ca: &Path,
    method: &str,
    url: &str,
    headers: &[(&str, String)],
    body: Vec<u8>,
) -> Result<(u16, Vec<u8>), Unreached> {
    tokio::time::timeout(
        REQUEST_TIMEOUT,
        request_once(ca, method, url, headers, body),
    )
    .await
    .map_err(|_| Unreached(format!("{url}: no answer within {REQUEST_TIMEOUT:?}")))?
}

async fn request_once(
    ca: &Path,
    method: &str,
    url: &str,
    headers: &[(&str, String)],
    body: Vec<u8>,
) -> Result<(u16, Vec<u8>), Unreached> {
    use http_body_util::BodyExt as _;

    let failed = |e: &dyn std::error::Error| Unreached(format!("{url}: {}", chain(e)));
    let uri: hyper::Uri = url.parse().map_err(|e| failed(&e))?;
    if uri.scheme_str() != Some("https") {
        return Err(Unreached(format!("{url}: not an https:// URL")));
    }
    let authority = uri
        .authority()
        .ok_or_else(|| Unreached(format!("{url}: no host")))?
        .clone();
    let host = authority
        .host()
        .trim_start_matches('[')
        .trim_end_matches(']')
        .to_owned();
    let port = authority.port_u16().unwrap_or(443);
    let name = rustls_pki_types::ServerName::try_from(host.clone()).map_err(|e| failed(&e))?;
    let connector = tokio_rustls::TlsConnector::from(std::sync::Arc::new(tls_trusting(ca)?));
    let tcp = tokio::net::TcpStream::connect((host.as_str(), port))
        .await
        .map_err(|e| failed(&e))?;
    let tls = connector.connect(name, tcp).await.map_err(|e| failed(&e))?;
    let (mut sender, connection) =
        hyper::client::conn::http1::handshake(hyper_util::rt::TokioIo::new(tls))
            .await
            .map_err(|e| failed(&e))?;
    tokio::spawn(async move {
        let _ = connection.await;
    });
    let mut request = hyper::Request::builder()
        .method(method)
        .uri(uri.path_and_query().map_or("/", |p| p.as_str()))
        .header(hyper::header::HOST, authority.as_str());
    for (name, value) in headers {
        request = request.header(*name, value.as_str());
    }
    let request = request
        .body(http_body_util::Full::new(hyper::body::Bytes::from(body)))
        .map_err(|e| failed(&e))?;
    let response = sender.send_request(request).await.map_err(|e| failed(&e))?;
    let status = response.status().as_u16();
    let bytes = response
        .into_body()
        .collect()
        .await
        .map_err(|e| failed(&e))?
        .to_bytes();
    Ok((status, bytes.to_vec()))
}

/// An error with its sources, one line.
pub fn chain(e: &dyn std::error::Error) -> String {
    let mut text = e.to_string();
    let mut source = e.source();
    while let Some(next) = source {
        text.push_str(": ");
        text.push_str(&next.to_string());
        source = next.source();
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_ca_file_is_read_at_each_request() {
        let dir = tempfile::tempdir().unwrap();
        let ca = dir.path().join("ca.crt");
        assert!(tls_trusting(&ca).is_err(), "missing");
        std::fs::write(&ca, "not a certificate").unwrap();
        assert!(tls_trusting(&ca).is_err(), "no certificate");
        let cert = rcgen::generate_simple_self_signed(vec!["s".into()]).unwrap();
        std::fs::write(&ca, cert.cert.pem()).unwrap();
        assert!(tls_trusting(&ca).is_ok(), "written after: read now");
    }
}
