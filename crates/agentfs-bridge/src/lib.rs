//! The files bridge's domain (docs/library/bridge.md): one request on a
//! forge's files branch, from its preview to its live patch's verdict, pure
//! over the values in `agentfs_contracts::bridge`. It decides; it reads no
//! forge, no volume and no clock. The service's `bridge` module and the
//! bridge binary's adapters carry its actions out.
//!
//! - [`base`]: the base rule (the merge base must be one projection), the
//!   touched names' table against the root's head, every commit's names
//!   checked, and the binding.
//! - [`rule`]: the approval rule, the clock's skew and the forge's run
//!   bounds.
//! - [`machine`]: the request's states, each observation's next state and
//!   actions, the order of approved requests and the dedup by tip.
//! - [`withdraw`]: what withdraws a queued request.
//! - [`moved`]: the `moved` holds in a row, over the bridge's own tips.
#![cfg_attr(not(test), no_std)]

extern crate alloc;

pub mod base;
pub mod machine;
pub mod moved;
pub mod rule;
pub mod withdraw;
