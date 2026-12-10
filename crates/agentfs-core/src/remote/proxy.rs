//! libgit2's proxy options for one connection, from the remote's proxy
//! that `agentfs_transport::proxy` reads and checks (docs/remotes.md).

use agentfs_contracts::replication::ProxySpec;
use agentfs_transport::proxy::git_uses_proxy;

/// libgit2's proxy options for a connection to `url` with `proxy`: the
/// proxy for an `https` URL, none for any other (plain `http`, SSH's own
/// transport, local paths). Without a proxy, libgit2 uses none and reads
/// no environment.
pub fn git_options<'a>(proxy: Option<&'a ProxySpec>, url: &str) -> git2::ProxyOptions<'a> {
    let mut options = git2::ProxyOptions::new();
    if let Some(proxy) = proxy
        && git_uses_proxy(url)
    {
        options.url(&proxy.url);
    }
    options
}
