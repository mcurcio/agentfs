//! The operating-system leaves agentfs uses outside the recording engine
//! too: advisory file locks, a file lock its holder's child processes
//! share, atomic files and directory syncs, confined
//! access to a directory tree, the mount table, the shared-filesystem check,
//! a filesystem sync several processes share, ending the processes of a
//! session, listening Unix sockets, and the allocator's arenas (docs/library/core.md
//! explains each). Linux system calls only: nothing here knows git, a volume
//! or a tree.

pub mod allocator;
pub mod block_device;
pub mod confined;
pub mod durable;
pub mod file_lock;
pub mod fsutil;
pub mod inherited_lock;
pub mod listening_socket;
pub mod mountinfo;
pub mod open_mark;
pub mod session;
pub mod shared_fs;
