//! `workspaceLease.ts`: work that removes, recreates or rewrites a folder holds it alone; terminals
//! opening there share it, and wait out whoever holds it alone.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock, Weak};

use tokio::sync::{OwnedRwLockReadGuard, OwnedRwLockWriteGuard, RwLock};

use super::paths;

fn lease(folder: &str) -> Arc<RwLock<()>> {
    static LEASES: OnceLock<Mutex<HashMap<String, Weak<RwLock<()>>>>> = OnceLock::new();
    let mut leases = LEASES
        .get_or_init(Mutex::default)
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let key = paths::resolve(&[folder]);
    if let Some(lease) = leases.get(&key).and_then(Weak::upgrade) {
        return lease;
    }
    leases.retain(|_, lease| lease.strong_count() > 0);
    let lease = Arc::new(RwLock::new(()));
    leases.insert(key, Arc::downgrade(&lease));
    lease
}

/// `withWorkspaceLease`. Not reentrant.
pub async fn exclusive(folder: &str) -> OwnedRwLockWriteGuard<()> {
    lease(folder).write_owned().await
}

/// `withSharedWorkspaceLease`.
pub async fn shared(folder: &str) -> OwnedRwLockReadGuard<()> {
    lease(folder).read_owned().await
}
