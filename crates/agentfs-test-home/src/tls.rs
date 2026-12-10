//! Tests only: a home over HTTPS. The HTTP front of [`crate::HttpHome`]
//! behind rustls, with a certificate of a fresh private CA made by rcgen for
//! `127.0.0.1`, so a client that is not given the CA file refuses it and one
//! given it (`agentfsCAInfo`) reaches the home.

use std::io::{self, BufReader, Write as _};
use std::net::{Shutdown, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use rcgen::{
    BasicConstraints, CertificateParams, CertifiedIssuer, DistinguishedName, DnType, IsCa, KeyPair,
};
use rustls::pki_types::{PrivateKeyDer, PrivatePkcs8KeyDer};

use crate::{HttpHome, Seen, Serve, TestHome};

/// An HTTPS front over a [`TestHome`]; stopped on drop.
pub struct HttpsHome {
    _dir: tempfile::TempDir,
    url: String,
    ca: PathBuf,
    front: HttpHome,
}

/// `e` as an I/O error.
fn other(e: impl std::fmt::Display) -> io::Error {
    io::Error::other(e.to_string())
}

impl TestHome {
    /// An HTTPS front over this home through `git http-backend`, on a
    /// loopback port, requiring `login` when given.
    ///
    /// # Errors
    ///
    /// The certificate could not be made or the listener bound.
    pub fn https(&self, login: Option<(&str, &str)>) -> io::Result<HttpsHome> {
        let dir = tempfile::tempdir()?;
        let (ca, leaf, key) = certificate()?;
        let ca_file = dir.path().join("ca.pem");
        std::fs::write(&ca_file, ca.pem())?;
        let config = rustls::ServerConfig::builder_with_provider(Arc::new(
            rustls::crypto::ring::default_provider(),
        ))
        .with_safe_default_protocol_versions()
        .map_err(other)?
        .with_no_client_auth()
        .with_single_cert(
            vec![leaf.der().clone()],
            PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(key.serialize_der())),
        )
        .map_err(other)?;
        let front = HttpHome::serve_over(self.backend(login), Some(Arc::new(config)))?;
        Ok(HttpsHome {
            _dir: dir,
            url: front.url().to_owned(),
            ca: ca_file,
            front,
        })
    }
}

/// A fresh private CA and a leaf for `127.0.0.1` it signs, with the
/// leaf's key. The two carry distinct names and the leaf names its issuer's
/// key (authority key identifier): with rcgen's default name on both and no
/// identifier, OpenSSL takes the leaf for self-signed and refuses it, while
/// GnuTLS accepts it.
fn certificate() -> io::Result<(
    CertifiedIssuer<'static, KeyPair>,
    rcgen::Certificate,
    KeyPair,
)> {
    let mut ca_params = CertificateParams::new(Vec::<String>::new()).map_err(other)?;
    ca_params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    ca_params.distinguished_name = DistinguishedName::new();
    ca_params
        .distinguished_name
        .push(DnType::CommonName, "agentfs test home CA");
    let ca = CertifiedIssuer::self_signed(ca_params, KeyPair::generate().map_err(other)?)
        .map_err(other)?;
    let key = KeyPair::generate().map_err(other)?;
    let mut leaf_params = CertificateParams::new(vec!["127.0.0.1".to_owned()]).map_err(other)?;
    leaf_params.distinguished_name = DistinguishedName::new();
    leaf_params
        .distinguished_name
        .push(DnType::CommonName, "127.0.0.1");
    leaf_params.use_authority_key_identifier_extension = true;
    let leaf = leaf_params.signed_by(&key, &ca).map_err(other)?;
    Ok((ca, leaf, key))
}

impl HttpsHome {
    /// `https://127.0.0.1:<port>/home.git`.
    pub fn url(&self) -> &str {
        &self.url
    }

    /// The private CA's certificate (PEM): what `agentfsCAInfo` names.
    pub fn ca_file(&self) -> &Path {
        &self.ca
    }

    /// Every `Authorization` header this front was sent, in order.
    pub fn logins_seen(&self) -> Vec<String> {
        self.front.logins_seen()
    }

    /// How many requests reached this front past its TLS handshake.
    pub fn requests_seen(&self) -> usize {
        self.front.requests_seen()
    }
}

/// One TLS connection's one request answered; closed after.
pub(crate) fn answer(
    config: Arc<rustls::ServerConfig>,
    stream: TcpStream,
    serve: &Serve,
    seen: &Mutex<Seen>,
) -> io::Result<()> {
    let tcp = stream.try_clone()?;
    let connection = rustls::ServerConnection::new(config).map_err(other)?;
    let mut reader = BufReader::new(rustls::StreamOwned::new(connection, stream));
    let answered = crate::answer_on(&mut reader, serve, seen);
    let tls = reader.get_mut();
    tls.conn.send_close_notify();
    let _ = tls.flush();
    let _ = tcp.shutdown(Shutdown::Both);
    answered
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The leaf verifies against the CA under OpenSSL, which git's
    /// libcurl uses on the CI runners (mutation: drop the distinct names
    /// and the authority key identifier; OpenSSL then answers "self-signed
    /// certificate").
    #[test]
    fn the_leaf_verifies_under_openssl() {
        let dir = tempfile::tempdir().unwrap();
        let (ca, leaf, _) = certificate().unwrap();
        let (ca_file, leaf_file) = (dir.path().join("ca.pem"), dir.path().join("leaf.pem"));
        std::fs::write(&ca_file, ca.pem()).unwrap();
        std::fs::write(&leaf_file, leaf.pem()).unwrap();
        let out = std::process::Command::new("openssl")
            .arg("verify")
            .arg("-CAfile")
            .arg(&ca_file)
            .arg(&leaf_file)
            .output()
            .expect("the openssl program");
        assert!(
            out.status.success(),
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
    }
}
