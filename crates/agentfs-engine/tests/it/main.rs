//! agentfs-engine's integration tests that can share one process, one module
//! each: one program to link instead of one per file (docs/development.md,
//! "Test programs"). A test file stays a program of its own when it needs the
//! process to itself: a process-wide counter or allocator, or a program CI
//! runs by name.

/// The libtest name of test `$name` in the calling module, as `--exact`
/// matches it: a test that runs another test of this program in a child
/// process (to kill it, or to give it its own limits) names it this way.
macro_rules! test_name {
    ($name:expr) => {
        $crate::qualified(module_path!(), $name)
    };
}

/// `name` qualified by `module` (a `module_path!()`) without the program's
/// own first segment.
fn qualified(module: &str, name: &str) -> String {
    match module.split_once("::") {
        Some((_, path)) => format!("{path}::{name}"),
        None => name.to_owned(),
    }
}

#[path = "../support/trees.rs"]
mod trees;

mod forms_baseline;
mod forms_stores;
mod state_area;
mod tree_actor;
mod tree_apply;
mod tree_clients;
mod tree_dir_landing;
mod tree_dirs;
mod tree_git;
mod tree_groups;
mod tree_keyed;
mod tree_landing_oracle;
mod tree_largest_file;
mod tree_line_rules;
mod tree_outside;
mod tree_overlay_limit;
mod tree_pages;
mod tree_patches;
mod tree_pending_saves;
mod tree_rename_order;
mod tree_replace;
mod tree_rules;
mod tree_store;
mod tree_take_objects;
mod tree_untrack;
mod tree_verify;
mod tree_whole;
