//! A failed push named for its log line and label, and a remote's URL with
//! its secret taken out: what the recording engine's pushes and a tree
//! volume's mirrors both report (docs/remotes.md).

use agentfs_contracts::replication::PushFailureKind;
use git2::{Error as GitError, ErrorClass, ErrorCode};

/// The userinfo (`user:pass`) of a `scheme://user:pass@host/…` URL.
fn userinfo(url: &str) -> Option<&str> {
    let (_, rest) = url.split_once("://")?;
    let end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let at = rest[..end].rfind('@')?;
    Some(&rest[..at]).filter(|u| !u.is_empty())
}

/// `url` with the userinfo of a `scheme://user:pass@host/…` URL replaced by
/// `***`.
pub fn redact_url(url: &str) -> String {
    match (userinfo(url), url.split_once("://")) {
        (Some(info), Some((scheme, rest))) => {
            format!("{scheme}://***@{}", &rest[info.len() + 1..])
        }
        _ => url.to_owned(),
    }
}

/// `message` with every copy of `url`'s userinfo replaced by `***`.
pub fn scrub_userinfo(message: &str, url: &str) -> String {
    match userinfo(url) {
        Some(info) => message.replace(info, "***"),
        None => message.to_owned(),
    }
}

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

    #[test]
    fn redacts_userinfo() {
        assert_eq!(
            redact_url("https://user:tok@example.com/r.git"),
            "https://***@example.com/r.git"
        );
        assert_eq!(
            redact_url("https://example.com/a@b"),
            "https://example.com/a@b"
        );
        assert_eq!(redact_url("git@host:r.git"), "git@host:r.git");
        assert_eq!(redact_url("/srv/r.git"), "/srv/r.git");
        assert_eq!(
            scrub_userinfo(
                "failed to resolve path 'file://u:pw@/x': nope",
                "file://u:pw@/x"
            ),
            "failed to resolve path 'file://***@/x': nope"
        );
        assert_eq!(scrub_userinfo("plain", "/x"), "plain");
    }
}
