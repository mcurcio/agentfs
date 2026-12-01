//! Each group's gate, outside the actor's lock: one member call at a time,
//! and a point's copy, so a point is its members at one instant while other
//! files' calls go on (docs/trees.md, "Members and points"). Lock order:
//! group gates in [`GroupKey`] order, then the actor; never a gate taken
//! with the actor locked.

use std::collections::BTreeSet;
use std::sync::{Condvar, Mutex, PoisonError};

use agentfs_contracts::TreeId;
use agentfs_forms::when::GroupKey;

/// The held gates of every group of the volume.
#[derive(Debug, Default)]
pub(crate) struct Groups {
    held: Mutex<BTreeSet<(TreeId, GroupKey)>>,
    opened: Condvar,
}

/// One hold of a group's gate: a member call's, from before its report to
/// after its file operation and its point, or a point's copy. Dropping it
/// opens the gate.
#[derive(Debug)]
pub(crate) struct GroupHeld<'a> {
    groups: &'a Groups,
    key: (TreeId, GroupKey),
}

impl GroupHeld<'_> {
    /// The tree and group held.
    pub(in crate::tree_actor) fn key(&self) -> &(TreeId, GroupKey) {
        &self.key
    }
}

impl Drop for GroupHeld<'_> {
    fn drop(&mut self) {
        let mut held = self
            .groups
            .held
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        held.remove(&self.key);
        drop(held);
        self.groups.opened.notify_all();
    }
}

impl Groups {
    /// Waits for `group`'s gate in `tree`, then holds it. Never called with
    /// the actor locked.
    pub(in crate::tree_actor) fn hold(&self, tree: TreeId, group: &GroupKey) -> GroupHeld<'_> {
        let key = (tree, group.clone());
        let mut held = self.held.lock().unwrap_or_else(PoisonError::into_inner);
        while held.contains(&key) {
            held = self
                .opened
                .wait(held)
                .unwrap_or_else(PoisonError::into_inner);
        }
        held.insert(key.clone());
        GroupHeld { groups: self, key }
    }

    /// Whether `group`'s gate in `tree` is held now (tests).
    #[cfg(test)]
    pub(in crate::tree_actor) fn is_held(&self, tree: TreeId, group: &GroupKey) -> bool {
        self.held
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .contains(&(tree, group.clone()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    fn key(path: &str) -> GroupKey {
        GroupKey(path.to_owned())
    }

    /// A group's second call waits for the first; another group's does not.
    #[test]
    fn a_gate_holds_its_group_only() {
        let groups = Arc::new(Groups::default());
        let first = groups.hold(TreeId::Root, &key("a.db"));
        // Another group, and the same path in another tree, pass at once.
        drop(groups.hold(TreeId::Root, &key("b.db")));
        drop(groups.hold(TreeId::Fork(3), &key("a.db")));
        let entered = Arc::new(AtomicBool::new(false));
        let waiter = {
            let (groups, entered) = (Arc::clone(&groups), Arc::clone(&entered));
            std::thread::spawn(move || {
                let _held = groups.hold(TreeId::Root, &key("a.db"));
                entered.store(true, Ordering::SeqCst);
            })
        };
        std::thread::sleep(std::time::Duration::from_millis(50));
        assert!(!entered.load(Ordering::SeqCst), "the group's gate is held");
        drop(first);
        waiter.join().unwrap();
        assert!(entered.load(Ordering::SeqCst));
        assert!(!groups.is_held(TreeId::Root, &key("a.db")));
    }
}
