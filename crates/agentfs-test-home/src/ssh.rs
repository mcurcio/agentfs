//! Tests only: a home over SSH. An in-process russh server on a loopback
//! port runs the real `git upload-pack` and `git receive-pack` on the home's
//! repository and logs each key a client offers, so a test sees that the
//! host key was checked before any authentication; a stalling server accepts
//! and never answers. The client side is a key the test makes with
//! `ssh-keygen` (OpenSSH, as the transport's clients use), with a passphrase
//! or without. No sshd is needed.
//!
//! The interface is frozen by milestone 2's interface commit; slice S6 writes
//! the bodies (the server moved from `agentfs-transport`'s
//! `ssh_transport::test_server`, which slice S7 deletes).
#![allow(
    dead_code,
    unused_variables,
    reason = "milestone 2's interface commit froze the interface; slice S6 writes the bodies"
)]

use std::io;
use std::path::{Path, PathBuf};

use crate::TestHome;

// The body's crate, named until slice S6 uses it.
use russh as _;

/// A client's key pair, written for OpenSSH.
pub struct SshClient {
    _dir: tempfile::TempDir,
    key: PathBuf,
    passphrase: Option<PathBuf>,
    public: String,
}

impl SshClient {
    /// A new ed25519 key, encrypted with `passphrase` when given (its file
    /// written beside it, 0400).
    ///
    /// # Errors
    ///
    /// `ssh-keygen` is missing or failed.
    pub fn new(passphrase: Option<&str>) -> io::Result<Self> {
        todo!()
    }

    /// The private key's file (0600).
    pub fn key_file(&self) -> &Path {
        &self.key
    }

    /// The passphrase's file, when the key has one.
    pub fn passphrase_file(&self) -> Option<&Path> {
        self.passphrase.as_deref()
    }

    /// The public key, OpenSSH's one-line form.
    pub fn public(&self) -> &str {
        &self.public
    }
}

/// An SSH front over a [`TestHome`]; stopped on drop.
pub struct SshHome {
    url: String,
    known_hosts: String,
}

impl TestHome {
    /// An SSH front over this home that accepts only `client`'s key.
    ///
    /// # Errors
    ///
    /// The listener could not be bound.
    pub fn ssh(&self, client: &SshClient) -> io::Result<SshHome> {
        todo!()
    }
}

impl SshHome {
    /// A server that accepts each connection and never answers: a stall.
    ///
    /// # Errors
    ///
    /// The listener could not be bound.
    pub fn stalling() -> io::Result<SshHome> {
        todo!()
    }

    /// `ssh://git@127.0.0.1:<port>/home.git`.
    pub fn url(&self) -> &str {
        &self.url
    }

    /// The known_hosts line of this server's host key (`[127.0.0.1]:<port>
    /// ssh-ed25519 ...`).
    pub fn known_hosts_line(&self) -> &str {
        &self.known_hosts
    }

    /// Every public key a client offered, in order; empty when no client
    /// reached authentication.
    pub fn offered(&self) -> Vec<String> {
        todo!()
    }
}
