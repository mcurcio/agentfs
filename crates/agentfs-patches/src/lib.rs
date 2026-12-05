//! The Patches domain (M6 slice S3a; docs/patches.md once it lands): the
//! patch queue's order and verdicts, pure over the values in
//! `agentfs_contracts::patches`. A run walks the inbox's patches in number
//! order against the row `refs/agentfs/patches` and names each next action:
//! take a patch (the service integrates it as a keyed fork made at its
//! base, landed by the ordinary fork rules), decide one without a fork,
//! stop, or end; then folds each verdict into the row. It reads no store,
//! makes no fork and decides no landing: whether a commit is on the root's
//! line is Trees', a landing the referee's.
#![cfg_attr(not(test), no_std)]

extern crate alloc;

mod run;

pub use run::{Next, PatchRun, Take, counts, fork_key};
