//! A remote's URL with its secret taken out: what the recording engine's
//! pushes and a tree volume's mirrors both report (docs/remotes.md).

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

#[cfg(test)]
mod tests {
    use super::*;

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
