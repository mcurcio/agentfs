//! A failed libgit2 push or fetch named for its log line and label
//! (docs/remotes.md). The redaction of a remote's URL is the transport's
//! (`agentfs_transport::failure`), shared with the tree volumes' mirrors.

use agentfs_contracts::replication::PushFailureKind;
use git2::{Error as GitError, ErrorClass, ErrorCode};

/// Maps a failed push to a failure kind. `negotiated` says whether libgit2
/// got as far as reading the remote's refs; anything failing before that is
/// treated as the remote being unreachable, except:
///
/// - a certificate error (a TLS certificate that failed verification, or an
///   SSH host key the SSH transport refused) is an untrusted host;
/// - an authentication error (from the credentials callback, or the SSH
///   transport's key being refused or unreadable) is an authentication
///   failure;
/// - a timeout is the remote being unreachable.
pub fn classify(err: &GitError, negotiated: bool) -> PushFailureKind {
    match err.code() {
        ErrorCode::Auth => return PushFailureKind::Auth,
        ErrorCode::NotFastForward => return PushFailureKind::NonFastForward,
        ErrorCode::Certificate => return PushFailureKind::UntrustedHost,
        ErrorCode::Timeout => return PushFailureKind::Unreachable,
        _ => {}
    }
    if !negotiated {
        return PushFailureKind::Unreachable;
    }
    match err.class() {
        ErrorClass::Net | ErrorClass::Http | ErrorClass::Ssh | ErrorClass::Ssl | ErrorClass::Os => {
            PushFailureKind::Unreachable
        }
        _ => PushFailureKind::Refused,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classify_errors() {
        let e = |code, class| GitError::new(code, class, "x");
        use PushFailureKind::*;
        assert_eq!(classify(&e(ErrorCode::Auth, ErrorClass::Http), true), Auth);
        assert_eq!(
            classify(&e(ErrorCode::Auth, ErrorClass::Callback), false),
            Auth
        );
        assert_eq!(
            classify(&e(ErrorCode::NotFastForward, ErrorClass::Reference), true),
            NonFastForward
        );
        for class in [ErrorClass::Ssl, ErrorClass::Ssh, ErrorClass::Net] {
            for negotiated in [false, true] {
                assert_eq!(
                    classify(&e(ErrorCode::Certificate, class), negotiated),
                    UntrustedHost
                );
            }
        }
        assert_eq!(classify(&e(ErrorCode::Auth, ErrorClass::Ssh), false), Auth);
        assert_eq!(
            classify(&e(ErrorCode::Timeout, ErrorClass::Ssh), true),
            Unreachable
        );
        assert_eq!(
            classify(&e(ErrorCode::GenericError, ErrorClass::Ssh), false),
            Unreachable
        );
        assert_eq!(
            classify(&e(ErrorCode::GenericError, ErrorClass::Reference), false),
            Unreachable
        );
        for class in [
            ErrorClass::Net,
            ErrorClass::Http,
            ErrorClass::Ssh,
            ErrorClass::Ssl,
            ErrorClass::Os,
        ] {
            assert_eq!(
                classify(&e(ErrorCode::GenericError, class), true),
                Unreachable,
                "{class:?}"
            );
        }
        assert_eq!(
            classify(&e(ErrorCode::GenericError, ErrorClass::Reference), true),
            Refused
        );
    }
}
