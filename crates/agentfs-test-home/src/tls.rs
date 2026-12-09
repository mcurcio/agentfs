//! Tests only: a home over HTTPS. The HTTP front of [`crate::HttpHome`]
//! behind rustls, with a certificate of a fresh private CA made by rcgen for
//! `127.0.0.1`, so a client that is not given the CA file refuses it and one
//! given it (`agentfsCAInfo`) reaches the home.

use std::io::{self, BufReader, Write as _};
use std::net::{Shutdown, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use rcgen::{BasicConstraints, CertificateParams, CertifiedIssuer, IsCa, KeyPair};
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
        let mut ca_params = CertificateParams::new(Vec::<String>::new()).map_err(other)?;
        ca_params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        let ca = CertifiedIssuer::self_signed(ca_params, KeyPair::generate().map_err(other)?)
            .map_err(other)?;
        let key = KeyPair::generate().map_err(other)?;
        let leaf = CertificateParams::new(vec!["127.0.0.1".to_owned()])
            .map_err(other)?
            .signed_by(&key, &ca)
            .map_err(other)?;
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
