//! `provider.install.*` and `provider.auth.*` (`ProviderInstallation`, `ProviderAuthService`):
//! which instances T3 can install or sign in, and the state streams clients watch.
//!
//! T3's own Codex installs here. The vendors' scripts (Codex and Claude) and Antigravity's installer
//! do not run in this server yet: their requests fail with a `ProviderSetupError` naming that,
//! while everything Node refuses is refused with Node's own words.

use serde_json::{Value, json};
use tokio::sync::mpsc;

use super::Providers;
use super::codex_installation::InstallError;
use crate::orchestration::str_field;
use crate::server_config::read_settings;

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

/// `VendorCliInstallation`'s idle state.
fn idle(driver: &str) -> Value {
    json!({"driver": driver, "operationId": null, "phase": "idle", "downloadedBytes": 0,
        "totalBytes": null, "version": null, "installedVersion": null, "canRemove": false,
        "message": null})
}

enum Route {
    Vendor(&'static str),
    /// T3's managed Codex download.
    Codex,
    Antigravity,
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
    let binary = entry["config"]["binaryPath"]
        .as_str()
        .map(str::trim)
        .unwrap_or_default()
        .to_owned();
    let custom = || {
        setup_error(
            instance_id,
            operation,
            "This instance uses a custom executable. Clear its binary path to manage installation in T3 Code.",
        )
    };
    match driver.as_str() {
        "codex" => {
            if refuse_custom_executable && !binary.is_empty() && binary != "codex" {
                return Err(custom());
            }
            Ok(if entry["config"]["setupMode"] == "managed" {
                Route::Codex
            } else {
                Route::Vendor("codex")
            })
        }
        "claudeAgent" => {
            if refuse_custom_executable && !binary.is_empty() && binary != "claude" {
                return Err(custom());
            }
            Ok(Route::Vendor("claudeAgent"))
        }
        "antigravity" => {
            if refuse_custom_executable && !binary.is_empty() {
                return Err(custom());
            }
            Ok(Route::Antigravity)
        }
        _ => Err(not_available()),
    }
}

fn not_ported(instance_id: &str, operation: &str) -> Value {
    setup_error(
        instance_id,
        operation,
        "This server cannot run this provider setup step yet.",
    )
}

fn install_error(instance_id: &str, error: &InstallError) -> Value {
    setup_error(instance_id, error.operation, &error.detail)
}

/// `provider.install.subscribe`: the installation's state, then its changes. Whoever watches it
/// can act on an update, so one is looked for now.
pub(crate) async fn install_subscribe(
    providers: &Providers,
    input: &Value,
) -> Result<mpsc::Receiver<Vec<Value>>, Value> {
    let instance_id = str_field(input, "instanceId").unwrap_or_default();
    match require_route(providers, instance_id, "observe-install", false)? {
        Route::Vendor(driver) => {
            let (tx, rx) = mpsc::channel(1);
            let _ = tx.try_send(vec![idle(driver)]);
            tokio::spawn(async move { tx.closed().await });
            Ok(rx)
        }
        Route::Antigravity => Err(not_ported(instance_id, "observe-install")),
        Route::Codex => {
            let installation = providers.status.managed.installation.clone();
            let settings = read_settings(&providers.engine().config.settings_path());
            let looks = settings.get("enableProviderUpdateChecks") != Some(&Value::Bool(false));
            let feed = installation.subscribe().await;
            if looks {
                tokio::spawn(async move { installation.check_for_update().await });
            }
            Ok(feed)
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
    providers: &Providers,
    tag: &str,
    input: &Value,
) -> Result<Value, Value> {
    let instance_id = str_field(input, "instanceId").unwrap_or_default();
    let installation = &providers.status.managed.installation;
    let failed = |error: InstallError| install_error(instance_id, &error);
    match tag {
        "provider.install.start" => match require_route(providers, instance_id, "install", true)? {
            Route::Codex => installation.start().await.map_err(failed),
            _ => Err(not_ported(instance_id, "install")),
        },
        "provider.install.cancel" => {
            let operation = str_field(input, "operationId").unwrap_or_default();
            match require_route(providers, instance_id, "cancel-install", false)? {
                Route::Codex => installation.cancel(operation).await.map_err(failed),
                // Nothing runs, so no operation id is current.
                Route::Vendor(_) => Err(setup_error(
                    instance_id,
                    "cancel",
                    "This installation is no longer current. Refresh its status before cancelling.",
                )),
                Route::Antigravity => Err(not_ported(instance_id, "cancel-install")),
            }
        }
        _ => match require_route(providers, instance_id, "remove-install", true)? {
            Route::Codex => {
                let protected = configured_executables(providers);
                let state = installation.remove(&protected).await.map_err(failed)?;
                for provider in providers.status.providers() {
                    if provider["driver"] == "codex"
                        && let Some(id) = str_field(&provider, "instanceId")
                    {
                        providers.status.refresh_only(Some(id)).await;
                    }
                }
                Ok(state)
            }
            Route::Vendor(_) => Err(setup_error(
                instance_id,
                "remove-install",
                "T3 Code did not install this CLI, so it cannot remove it. Use the vendor's uninstall steps.",
            )),
            Route::Antigravity => Err(not_ported(instance_id, "remove-install")),
        },
    }
}
