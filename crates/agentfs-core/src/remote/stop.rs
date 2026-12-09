//! A push's stop at shutdown as libgit2's push negotiation reads it: the
//! stop itself is the transport's (`agentfs_transport::stop`), shared with
//! the tree volumes' mirrors.

use agentfs_transport::stop::PushStop;

/// [`PushStop::enter`] for libgit2's callbacks: at the end of a push's
/// negotiation, the update begins (for a `local` push), or the push is
/// refused because the stop was cancelled.
///
/// # Errors
///
/// A [`git2::Error`] carrying the transport's `Cancelled` message, so
/// libgit2 ends the push with nothing sent.
pub fn enter(stop: &PushStop, local: bool) -> Result<(), git2::Error> {
    stop.enter(local)
        .map_err(|cancelled| git2::Error::from_str(&cancelled.to_string()))
}
