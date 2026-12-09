//! `agentfs server-hook pre-receive`: the chart's git server's one hook
//! (docs/target-architecture/future/remote-backed-rework.md, "The chart's git
//! server as a full remote"). git's `receive-pack` runs it in a volume's
//! repository with the push's updates on its standard input and nginx's
//! `REMOTE_USER` in its environment; it hands both to
//! `agentfs_service::server_pre_receive` and refuses the whole push (exit 1,
//! the reason on its standard error, which git relays) when the service
//! does. The judges are the domains', reached only through the service.
//!
//! The interface is frozen by milestone 2's interface commit; slice S5 writes
//! the body and its subcommand.
#![allow(
    dead_code,
    unused_variables,
    reason = "milestone 2's interface commit froze the interface; slice S5 writes the body"
)]

use std::path::Path;
use std::process::ExitCode;

/// The hook, run by `git receive-pack` in the repository `git_dir`: exit 0
/// admits the push, 1 refuses it whole.
pub(crate) fn pre_receive(git_dir: &Path) -> anyhow::Result<ExitCode> {
    todo!()
}
