//! Tests only: a home on real git for the tests of the lease and the
//! transport (docs/target-architecture/future/remote-backed-rework.md,
//! "Verification"). A bare repository that advertises `atomic` (or not), a
//! `pre-receive` hook that pauses a push on a FIFO until the test releases
//! it, a client killed with its push half sent, a stale ref lock planted, an
//! operator's write, and an HTTP front over `git http-backend` that can
//! redirect and logs each login it is sent. It runs the `git` program and
//! depends on no agentfs crate, so the model, the conformance replay and the
//! engines' tests may all use it.
//!
//! The interface is frozen by slice S1a; slice S1b writes the bodies and may
//! add helpers its tests need.
#![allow(
    unused_variables,
    dead_code,
    reason = "slice S1a froze the interface; slice S1b writes the bodies"
)]

use std::collections::BTreeMap;
use std::io;
use std::path::Path;

/// A bare repository in a temporary directory, removed on drop.
pub struct TestHome {
    dir: tempfile::TempDir,
}

impl TestHome {
    /// A home whose receive-pack advertises `atomic`, with
    /// `core.logAllRefUpdates=always`.
    ///
    /// # Errors
    ///
    /// The directory or `git init` failed.
    pub fn new() -> io::Result<Self> {
        todo!("slice S1b")
    }

    /// A home whose receive-pack does not advertise `atomic`
    /// (`receive.advertiseAtomic=false`).
    ///
    /// # Errors
    ///
    /// As [`TestHome::new`].
    pub fn without_atomic() -> io::Result<Self> {
        todo!("slice S1b")
    }

    /// The bare repository.
    pub fn path(&self) -> &Path {
        todo!("slice S1b")
    }

    /// `file://` and the path.
    pub fn url(&self) -> String {
        todo!("slice S1b")
    }

    /// Every ref and its commit's hex, as `git for-each-ref` lists them.
    ///
    /// # Errors
    ///
    /// `git` failed.
    pub fn refs(&self) -> io::Result<BTreeMap<String, String>> {
        todo!("slice S1b")
    }

    /// An operator's `git update-ref name to`, past every hook.
    ///
    /// # Errors
    ///
    /// `git` failed.
    pub fn operator_write(&self, name: &str, to: &str) -> io::Result<()> {
        todo!("slice S1b")
    }

    /// `<name>.lock` left as a killed receive-pack leaves it.
    ///
    /// # Errors
    ///
    /// The file could not be written.
    pub fn plant_ref_lock(&self, name: &str) -> io::Result<()> {
        todo!("slice S1b")
    }

    /// The next push waits in `pre-receive`, its objects in quarantine,
    /// until [`Pause::release`].
    ///
    /// # Errors
    ///
    /// The hook or its FIFOs could not be made.
    pub fn pause_in_pre_receive(&self) -> io::Result<Pause> {
        todo!("slice S1b")
    }

    /// The next push's client is killed once its pack is sent, and its
    /// receive-pack left to finish: a reply lost after the server applied
    /// the update.
    ///
    /// # Errors
    ///
    /// The hook could not be made.
    pub fn kill_client_keep_server(&self) -> io::Result<()> {
        todo!("slice S1b")
    }

    /// An HTTP front over this home through `git http-backend`, on a
    /// loopback port, requiring `login` when given.
    ///
    /// # Errors
    ///
    /// The listener could not be bound.
    pub fn http(&self, login: Option<(&str, &str)>) -> io::Result<HttpHome> {
        todo!("slice S1b")
    }
}

/// A push held in `pre-receive`.
pub struct Pause {
    dir: tempfile::TempDir,
}

impl Pause {
    /// Blocks until the paused push reaches the hook.
    ///
    /// # Errors
    ///
    /// The FIFO could not be read.
    pub fn arrived(&self) -> io::Result<()> {
        todo!("slice S1b")
    }

    /// Lets the paused push go on.
    ///
    /// # Errors
    ///
    /// The FIFO could not be written.
    pub fn release(self) -> io::Result<()> {
        todo!("slice S1b")
    }
}

/// An HTTP front over a [`TestHome`], or a redirect to one.
pub struct HttpHome {
    url: String,
}

impl HttpHome {
    /// A front at another loopback port that answers every request with a
    /// redirect to `to`.
    ///
    /// # Errors
    ///
    /// The listener could not be bound.
    pub fn redirecting_to(to: &HttpHome) -> io::Result<HttpHome> {
        todo!("slice S1b")
    }

    /// `http://127.0.0.1:<port>/home.git`.
    pub fn url(&self) -> &str {
        &self.url
    }

    /// Every `Authorization` header this front was sent, in order.
    pub fn logins_seen(&self) -> Vec<String> {
        todo!("slice S1b")
    }
}
