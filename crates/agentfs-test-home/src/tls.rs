//! Tests only: a home over HTTPS. The HTTP front of [`crate::HttpHome`]
//! behind rustls, with a certificate of a fresh private CA made by rcgen for
//! `127.0.0.1`, so a client that is not given the CA file refuses it and one
//! given it (`agentfsCAInfo`) reaches the home.
//!
//! The interface is frozen by milestone 2's interface commit; slice S6 writes
//! the bodies.
#![allow(
    dead_code,
    unused_variables,
    reason = "milestone 2's interface commit froze the interface; slice S6 writes the bodies"
)]

use std::io;
use std::path::{Path, PathBuf};

use crate::TestHome;

// The bodies' crates, named until slice S6 uses them.
use rcgen as _;
use rustls as _;

/// An HTTPS front over a [`TestHome`]; stopped on drop.
pub struct HttpsHome {
    _dir: tempfile::TempDir,
    url: String,
    ca: PathBuf,
}

impl TestHome {
    /// An HTTPS front over this home through `git http-backend`, on a
    /// loopback port, requiring `login` when given.
    ///
    /// # Errors
    ///
    /// The certificate could not be made or the listener bound.
    pub fn https(&self, login: Option<(&str, &str)>) -> io::Result<HttpsHome> {
        todo!()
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
        todo!()
    }
}
