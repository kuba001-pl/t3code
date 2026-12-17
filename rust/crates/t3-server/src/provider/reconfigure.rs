//! `ProviderInstanceRegistry.reconcile` after a settings change: an instance whose runtime
//! configuration changed, or that was removed, releases its sessions (`releaseWhenRetired`), and
//! a changed or new instance is checked again, as its rebuilt `ManagedServerProvider` would be.

use std::collections::HashMap;
use std::sync::Arc;

use serde_json::Value;
use tokio::sync::broadcast::error::RecvError;

use super::Providers;
use crate::SharedState;

/// `withoutPresentation`: labels and the usage grant do not rebuild an instance.
pub(crate) fn runtime_entry(entry: &Value) -> Value {
    let mut runtime = entry.clone();
    if let Some(fields) = runtime.as_object_mut() {
        for key in ["displayName", "accentColor", "usageAccess"] {
            fields.remove(key);
        }
    }
    runtime
}

fn runtime_entries(providers: &Providers) -> HashMap<String, (String, Value)> {
    let settings = crate::server_config::read_settings(&providers.engine().config.settings_path());
    crate::server_config::read_providers(std::path::Path::new("/nonexistent"), &settings)
        .iter()
        .filter_map(|placeholder| placeholder["instanceId"].as_str())
        .filter_map(|id| {
            let (driver, entry) = super::setup::instance(providers, id)?;
            Some((id.to_owned(), (driver, runtime_entry(&entry))))
        })
        .collect()
}

pub fn start(state: &SharedState) {
    let providers = state.orchestrator.providers.clone();
    let mut changes = state.host.settings.subscribe();
    let mut previous = runtime_entries(&providers);
    tokio::spawn(async move {
        loop {
            if let Err(RecvError::Closed) = changes.recv().await {
                return;
            }
            let next = runtime_entries(&providers);
            let retired: Vec<String> = previous
                .iter()
                .filter(|(id, entry)| next.get(*id) != Some(*entry))
                .map(|(id, _)| id.clone())
                .collect();
            let built: Vec<String> = next
                .keys()
                .filter(|id| !previous.contains_key(*id) || retired.contains(id))
                .cloned()
                .collect();
            previous = next;
            reconcile(&providers, retired, built).await;
        }
    });
}

async fn reconcile(providers: &Arc<Providers>, retired: Vec<String>, built: Vec<String>) {
    for instance_id in retired.iter().chain(&built) {
        super::auth::rebuild(providers, instance_id);
    }
    for instance_id in &retired {
        providers.close_instance_sessions(instance_id).await;
    }
    for instance_id in built {
        let status = providers.status.clone();
        tokio::spawn(async move { status.recheck(&instance_id).await });
    }
}
