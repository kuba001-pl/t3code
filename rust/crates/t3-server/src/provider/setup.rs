//! `provider.install.*` and `provider.auth.*` (`ProviderInstallation`, `ProviderAuthService`):
//! which instances T3 can install or sign in, and the state streams clients watch.

use std::sync::Arc;

use serde_json::{Value, json};
use tokio::sync::broadcast::{self, error::RecvError};
use tokio::sync::mpsc;

use super::Providers;
use super::codex_installation::InstallError;
use super::vendor_install::VendorInstall;
use crate::orchestration::str_field;
use crate::server_config::read_settings;

type Env = Vec<(String, String)>;

/// `ProviderSetupError`.
fn setup_error(instance_id: &str, operation: &str, detail: &str) -> Value {
    json!({"_tag": "ProviderSetupError", "instanceId": instance_id, "operation": operation,
        "detail": detail})
}

/// The instance's driver and settings entry, `None` when the registry has no such instance.
pub(crate) fn instance(providers: &Providers, instance_id: &str) -> Option<(String, Value)> {
    let settings = read_settings(&providers.engine().config.settings_path());
    let placeholders =
        crate::server_config::read_providers(std::path::Path::new("/nonexistent"), &settings);
    let placeholder = placeholders
        .iter()
        .find(|p| p["instanceId"] == instance_id)?;
    // Drivers this build does not register have no instance (`listUnavailable`).
    if placeholder["availability"] == "unavailable" {
        return None;
    }
    let entry = super::instance_entry(&providers.engine().config, instance_id);
    Some((
        str_field(placeholder, "driver")
            .unwrap_or_default()
            .to_owned(),
        entry,
    ))
}

enum Route {
    Vendor(Arc<VendorInstall>, Env),
    /// T3's managed Codex download.
    Codex,
    Antigravity(Env),
}

/// `ProviderInstallation.requireRoute`.
fn require_route(
    providers: &Providers,
    instance_id: &str,
    operation: &str,
    refuse_custom_executable: bool,
) -> Result<Route, Value> {
    let not_available = || {
        setup_error(
            instance_id,
            operation,
            "Installation is not available for this provider instance.",
        )
    };
    let (driver, entry) = instance(providers, instance_id).ok_or_else(not_available)?;
    let binary = str_field(&entry["config"], "binaryPath")
        .map(str::trim)
        .unwrap_or_default();
    let vendors = &providers.status.vendors;
    let (name, vendor) = match driver.as_str() {
        "codex" => ("codex", vendors.codex()),
        "claudeAgent" => ("claude", vendors.claude()),
        "antigravity" => ("", vendors.antigravity()),
        _ => return Err(not_available()),
    };
    if refuse_custom_executable && !binary.is_empty() && binary != name {
        return Err(setup_error(
            instance_id,
            operation,
            "This instance uses a custom executable. Clear its binary path to manage installation in T3 Code.",
        ));
    }
    // The scripts install into a folder of their own, so the check after them looks there too.
    let mut env = super::maintenance::merged_env(&super::acp_flavor::instance_env(&entry));
    super::vendor_path::append(&mut env);
    Ok(match driver.as_str() {
        "antigravity" => Route::Antigravity(env),
        "codex" if entry["config"]["setupMode"] == "managed" => Route::Codex,
        _ => Route::Vendor(vendor.clone(), env),
    })
}

fn install_error(instance_id: &str, error: &InstallError) -> Value {
    setup_error(instance_id, error.operation, &error.detail)
}

/// Every state of a vendor's install, from the one now.
fn watch_vendor(vendor: &VendorInstall) -> mpsc::Receiver<Vec<Value>> {
    let (tx, rx) = mpsc::channel(64);
    let (mut changes, mut state) = vendor.follow();
    tokio::spawn(async move {
        while tx.send(vec![state]).await.is_ok() {
            let Some(next) = next_change(&mut changes, &tx).await else {
                return;
            };
            state = next;
        }
    });
    rx
}

/// The next state, `None` once nobody waits for it.
async fn next_change(
    changes: &mut broadcast::Receiver<Value>,
    tx: &mpsc::Sender<Vec<Value>>,
) -> Option<Value> {
    loop {
        let change = tokio::select! {
            change = changes.recv() => change,
            () = tx.closed() => return None,
        };
        match change {
            Ok(change) => return Some(change),
            Err(RecvError::Lagged(_)) => {}
            Err(RecvError::Closed) => return None,
        }
    }
}

/// Google's script and T3's own runtime as one install: the script's operation is the newest news
/// until the runtime changes and sets it to idle.
async fn watch_antigravity(status: &super::status::Status) -> mpsc::Receiver<Vec<Value>> {
    let mut managed = status.antigravity.installation().subscribe().await;
    let mut vendor = watch_vendor(status.vendors.antigravity());
    let (tx, rx) = mpsc::channel(64);
    tokio::spawn(async move {
        let (Some(mut of_vendor), Some(mut of_managed)) = (vendor.recv().await, managed.recv().await)
        else {
            return;
        };
        loop {
            let shown = match of_vendor.last() {
                Some(state) if state["phase"] != "idle" => of_vendor.clone(),
                _ => of_managed.clone(),
            };
            if tx.send(shown).await.is_err() {
                return;
            }
            let next = tokio::select! {
                next = vendor.recv() => next.map(|next| of_vendor = next),
                next = managed.recv() => next.map(|next| of_managed = next),
                () = tx.closed() => None,
            };
            if next.is_none() {
                return;
            }
        }
    });
    rx
}

/// `provider.install.subscribe`: the installation's state, then its changes. Whoever watches it
/// can act on an update, so one is looked for now.
pub(crate) async fn install_subscribe(
    providers: &Providers,
    input: &Value,
) -> Result<mpsc::Receiver<Vec<Value>>, Value> {
    let instance_id = str_field(input, "instanceId").unwrap_or_default();
    let route = require_route(providers, instance_id, "observe-install", false)?;
    let settings = read_settings(&providers.engine().config.settings_path());
    let looks = settings.get("enableProviderUpdateChecks") != Some(&Value::Bool(false));
    let status = &providers.status;
    Ok(match route {
        Route::Vendor(vendor, _) => watch_vendor(&vendor),
        Route::Antigravity(_) => {
            let installation = status.antigravity.installation().clone();
            let feed = watch_antigravity(status).await;
            if looks {
                tokio::spawn(async move { installation.check_for_update().await });
            }
            feed
        }
        Route::Codex => {
            let installation = status.managed.installation.clone();
            let feed = installation.subscribe().await;
            if looks {
                tokio::spawn(async move { installation.check_for_update().await });
            }
            feed
        }
    })
}

/// Google's script first, so that `agy` lands on the PATH like an install by hand. A managed
/// runtime that is already there keeps its own updates, and a usable `agy` on the PATH means that
/// the managed one is what was asked for.
async fn start_antigravity(
    status: &super::status::Status,
    env: Env,
) -> Result<Value, InstallError> {
    let managed = status.antigravity.installation();
    let vendor = status.vendors.antigravity();
    let running = vendor.state();
    let is_running = matches!(
        running["phase"].as_str(),
        Some("downloading" | "extracting" | "verifying")
    );
    let wants_managed = !is_running
        && (managed.state()["canRemove"] == true || managed.compatible_path(&env).await.is_some());
    if wants_managed {
        managed.start().await
    } else {
        vendor.start(env, Some(managed.clone())).await
    }
}

/// Checks the instances an install serves once it succeeded, for the server's lifetime: an update
/// starts installs too, and one can finish while every client is away.
pub(super) fn follow_installs(providers: &Arc<Providers>) {
    let status = &providers.status;
    let vendors = &status.vendors;
    let sources = [
        ("antigravity", status.antigravity.installation().changes()),
        ("antigravity", vendors.antigravity().follow().0),
        ("claudeAgent", vendors.claude().follow().0),
        ("codex", vendors.codex().follow().0),
    ];
    for (index, (driver, mut changes)) in sources.into_iter().enumerate() {
        let providers = Arc::downgrade(providers);
        tokio::spawn(async move {
            let mut last = Value::Null;
            loop {
                let state = match changes.recv().await {
                    Ok(state) => state,
                    Err(RecvError::Lagged(_)) => continue,
                    Err(RecvError::Closed) => return,
                };
                if state["phase"] != "succeeded"
                    || state["operationId"].is_null()
                    || state["operationId"] == last
                {
                    continue;
                }
                last = state["operationId"].clone();
                // The runtime T3 manages reports for itself.
                if index == 1 && state["source"] != "local" {
                    continue;
                }
                let Some(providers) = providers.upgrade() else {
                    return;
                };
                if driver == "antigravity" {
                    check_managed_runtime(&providers).await;
                } else {
                    refresh_driver(&providers, driver).await;
                }
            }
        });
    }
}

/// Every instance without an executable of its own runs the one managed runtime.
async fn check_managed_runtime(providers: &Arc<Providers>) {
    for provider in providers.status.providers() {
        let id = str_field(&provider, "instanceId").unwrap_or_default();
        if provider["enabled"] != true {
            continue;
        }
        let Some(instance) = providers.status.antigravity(id) else {
            continue;
        };
        if instance.binary.is_empty() {
            if let Err(error) = instance.refresh_models().await {
                eprintln!("antigravity: {error}");
            }
            super::auth::refresh(providers, Some(id)).await;
        }
    }
}

async fn refresh_driver(providers: &Arc<Providers>, driver: &str) {
    for provider in providers.status.providers() {
        if provider["driver"] == driver
            && let Some(id) = str_field(&provider, "instanceId")
        {
            super::auth::refresh(providers, Some(id)).await;
        }
    }
}

/// Every executable an instance names, as it is written and where it leads.
fn configured_executables(providers: &Providers) -> Vec<String> {
    let config = &providers.engine().config;
    let settings = read_settings(&config.settings_path());
    let instances = settings.get("providerInstances").and_then(Value::as_object);
    let mut paths = Vec::new();
    for id in instances.into_iter().flat_map(|instances| instances.keys()) {
        let entry = super::instance_entry(config, id);
        let binary = str_field(&entry["config"], "binaryPath").unwrap_or_default();
        if !binary.trim().is_empty() {
            let mut env: Vec<(String, String)> = std::env::vars().collect();
            env.extend(super::acp_flavor::instance_env(&entry));
            let found = super::maintenance::resolve_command(binary.trim(), &env);
            paths.push(binary.trim().to_owned());
            paths.extend(found);
        }
    }
    paths
}

/// The unary `provider.install.*` requests.
pub(crate) async fn install(
    providers: &Arc<Providers>,
    tag: &str,
    input: &Value,
) -> Result<Value, Value> {
    let instance_id = str_field(input, "instanceId").unwrap_or_default();
    let status = &providers.status;
    let codex = &status.managed.installation;
    let antigravity = status.antigravity.installation();
    let failed = |error: InstallError| install_error(instance_id, &error);
    match tag {
        "provider.install.start" => {
            match require_route(providers, instance_id, "install", true)? {
                Route::Codex => codex.start().await,
                Route::Vendor(vendor, env) => vendor.start(env, None).await,
                Route::Antigravity(env) => start_antigravity(status, env).await,
            }
            .map_err(failed)
        }
        "provider.install.cancel" => {
            let operation = str_field(input, "operationId").unwrap_or_default();
            match require_route(providers, instance_id, "cancel-install", false)? {
                Route::Codex => codex.cancel(operation).await,
                Route::Vendor(vendor, _) => vendor.cancel(operation).await,
                // The script's install refuses only the ids it does not own.
                Route::Antigravity(_) => match status.vendors.antigravity().cancel(operation).await {
                    Err(_) => antigravity.cancel(operation).await,
                    cancelled => cancelled,
                },
            }
            .map_err(failed)
        }
        _ => {
            let route = require_route(providers, instance_id, "remove-install", true)?;
            let (driver, removed) = match route {
                Route::Codex => {
                    let protected = configured_executables(providers);
                    ("codex", codex.remove(&protected).await)
                }
                Route::Antigravity(_) => {
                    let protected = configured_executables(providers);
                    ("antigravity", antigravity.remove(&protected).await)
                }
                Route::Vendor(..) => {
                    return Err(setup_error(
                        instance_id,
                        "remove-install",
                        "T3 Code did not install this CLI, so it cannot remove it. Use the vendor's uninstall steps.",
                    ));
                }
            };
            let state = removed.map_err(failed)?;
            refresh_driver(providers, driver).await;
            Ok(state)
        }
    }
}
