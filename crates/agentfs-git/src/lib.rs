//! Git as agentfs uses it below both engines: the `git` program run in an
//! environment of its own, with the count of the children it starts, what
//! each command cost ([`git_child`]) and
//! every repack's memory bounds, and the process's one libgit2 setup (the
//! `libgit2` feature, on by default). docs/architecture.md, "Technology
//! choices", says why each runs where it does. Nothing here knows a volume,
//! a tree's layout or a recording rule.

mod child_usage;
pub mod commit_graph;
pub mod geometry;
pub mod git_child;
pub mod git_cli;
#[cfg(feature = "libgit2")]
mod setup;
#[cfg(feature = "libgit2")]
mod shared;
pub mod stale_locks;

#[cfg(feature = "libgit2")]
pub use setup::init;
#[cfg(feature = "libgit2")]
pub use shared::open_shared;

/// How long a remote may take to accept a connection: libgit2's limit,
/// which `init` sets, and the `git` program's.
pub const SERVER_CONNECT_TIMEOUT_MS: std::ffi::c_int = 30_000;
/// How long a read or write to a remote may stall: libgit2's limit, which
/// [`init`] sets, and the `git` program's.
pub const SERVER_IO_TIMEOUT_MS: std::ffi::c_int = 300_000;
