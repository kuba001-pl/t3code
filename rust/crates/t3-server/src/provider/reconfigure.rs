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
    for instance_id in previous.keys() {
        super::codex_watch::follow(&providers, instance_id);
    }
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
        // Its card is built from the settings as they are now, or gone with the instance.
        if providers.status.antigravity(instance_id).is_none() {
            providers.status.antigravity.remove(instance_id);
        }
        providers.status.workspaces.forget(instance_id);
        providers.status.codex_helpers.forget(instance_id);
        super::opencode_catalog::forget(instance_id);
        super::claude_routes::forget(instance_id);
        super::claude_probe::forget_answer(instance_id);
        super::codex_watch::follow(providers, instance_id);
    }
    for instance_id in &retired {
        providers.close_instance_sessions(instance_id).await;
    }
    for instance_id in built {
        let status = providers.status.clone();
        tokio::spawn(async move { status.recheck(&instance_id).await });
    }
}

/// Closes the sessions of the instances whose secrets are no longer those of `before`.
async fn retire_changed(providers: &Arc<Providers>, before: &HashMap<String, Value>) {
    let settings = crate::server_config::read_settings(&providers.engine().config.settings_path());
    let retired = super::secret_references::resolved(&settings)
        .into_iter()
        .filter(|(id, instance)| before.get(id).is_some_and(|before| before != instance))
        .map(|(id, _)| id)
        .collect();
    reconcile(providers, retired, Vec::new()).await;
}

/// `ProviderInstanceRegistry.reloadSecrets`: asks the secret providers again, for one instance or
/// for all. The caller checks the instances afterwards.
pub(crate) async fn reload_secrets(providers: &Arc<Providers>, only: Option<&str>) {
    let settings = crate::server_config::read_settings(&providers.engine().config.settings_path());
    let before = super::secret_references::resolved(&settings);
    super::secret_references::read(&settings, only, true).await;
    retire_changed(providers, &before).await;
}

/// `SecretCheck.check`: whether a secret can be read now. The enabled instances that use it run
/// with the value read.
pub(crate) async fn check_secret(providers: &Arc<Providers>, reference: &Value) -> bool {
    let settings = crate::server_config::read_settings(&providers.engine().config.settings_path());
    let before = super::secret_references::resolved(&settings);
    if !super::secret_references::read_one(&settings, reference).await {
        return false;
    }
    retire_changed(providers, &before).await;
    let instances = settings.get("providerInstances").and_then(Value::as_object);
    for (id, instance) in instances.into_iter().flatten() {
        if crate::server_config::instance_enabled(id, Some(instance))
            && super::secret_references::uses(instance, reference)
        {
            providers.status.refresh_only(Some(id)).await;
        }
    }
    true
}
