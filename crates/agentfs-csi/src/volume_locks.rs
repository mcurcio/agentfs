//! One lock per volume of this node, for whoever changes what a host of it
//! would start on: its claim record, its settings, its host.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, PoisonError};

use tokio::sync::{Mutex as AsyncMutex, OwnedMutexGuard};

/// The locks, by name, each made on first use. A clone shares them.
#[derive(Debug, Clone, Default)]
pub struct VolumeLocks(Arc<Mutex<HashMap<String, Arc<AsyncMutex<()>>>>>);

impl VolumeLocks {
    fn of(&self, name: &str) -> Arc<AsyncMutex<()>> {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .entry(name.to_owned())
            .or_default()
            .clone()
    }

    /// The lock of `name`, waited for.
    pub async fn hold(&self, name: &str) -> OwnedMutexGuard<()> {
        self.of(name).lock_owned().await
    }

    /// The lock of `name`, unless somebody holds it.
    pub fn try_hold(&self, name: &str) -> Option<OwnedMutexGuard<()>> {
        self.of(name).try_lock_owned().ok()
    }
}
