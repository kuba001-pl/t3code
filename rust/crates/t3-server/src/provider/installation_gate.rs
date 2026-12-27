//! `ProviderInstallationGate`: opening a session and generating text wait while the CLI they start
//! is being updated, and an update waits for the ones already on their way. A turn that runs in
//! an open session holds nothing.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use tokio::sync::{OwnedRwLockReadGuard, OwnedRwLockWriteGuard, RwLock};

use super::lock;

/// Tokio's lock is fair, so work that comes after a waiting update queues behind it.
#[derive(Default)]
pub struct InstallationGate {
    gates: Mutex<HashMap<String, Arc<RwLock<()>>>>,
}

impl InstallationGate {
    fn of(&self, instance_id: &str) -> Arc<RwLock<()>> {
        lock(&self.gates)
            .entry(instance_id.to_owned())
            .or_default()
            .clone()
    }

    /// `execute`: held while provider work starts the instance's CLI. Must not be held twice by
    /// one task, because an update may wait in between.
    pub async fn hold(&self, instance_id: &str) -> OwnedRwLockReadGuard<()> {
        self.of(instance_id).read_owned().await
    }

    /// `update`: held while the installation these instances share changes.
    pub async fn update(&self, instance_ids: &[String]) -> Vec<OwnedRwLockWriteGuard<()>> {
        let mut ids = instance_ids.to_vec();
        // A stable order keeps two updates that share instances from waiting for each other.
        ids.sort();
        ids.dedup();
        let mut held = Vec::new();
        for id in ids {
            held.push(self.of(&id).write_owned().await);
        }
        held
    }
}
