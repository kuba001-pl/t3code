//! `provider.install.*` and `provider.auth.*` (`ProviderInstallation`, `ProviderAuthService`):
//! which instances T3 can install or sign in, and the state streams clients watch.
//!
//! Installs run the vendors' own scripts (Codex and Claude) and sign-in runs each driver's auth
//! controller. Neither runs in this server yet: their requests fail with a `ProviderSetupError`
//! naming that, while everything Node refuses is refused with Node's own words.

use serde_json::{Value, json};

use super::Providers;
use crate::orchestration::str_field;
use crate::server_config::read_settings;

/// `ProviderSetupError`.
fn setup_error(instance_id: &str, operation: &str, detail: &str) -> Value {
    json!({"_tag": "ProviderSetupError", "instanceId": instance_id, "operation": operation,
        "detail": detail})
}

/// The instance's driver and settings entry, `None` when the registry has no such instance.
fn instance(providers: &Providers, instance_id: &str) -> Option<(String, Value)> {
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
    let entry = settings
        .get("providerInstances")
        .and_then(|instances| instances.get(instance_id))
        .cloned()
        .unwrap_or(Value::Null);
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
    /// T3's managed Codex download or Antigravity's installer pair.
    Managed,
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
                Route::Managed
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
            Ok(Route::Managed)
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

/// `provider.install.subscribe`: the installation's state, then its changes.
pub(crate) fn install_subscribe(providers: &Providers, input: &Value) -> Result<Value, Value> {
    let instance_id = str_field(input, "instanceId").unwrap_or_default();
    match require_route(providers, instance_id, "observe-install", false)? {
        Route::Vendor(driver) => Ok(idle(driver)),
        Route::Managed => Err(not_ported(instance_id, "observe-install")),
    }
}

/// The unary `provider.install.*` requests.
pub(crate) fn install(providers: &Providers, tag: &str, input: &Value) -> Result<Value, Value> {
    let instance_id = str_field(input, "instanceId").unwrap_or_default();
    match tag {
        "provider.install.start" => {
            require_route(providers, instance_id, "install", true)?;
            Err(not_ported(instance_id, "install"))
        }
        "provider.install.cancel" => {
            match require_route(providers, instance_id, "cancel-install", false)? {
                // Nothing runs, so no operation id is current.
                Route::Vendor(_) => Err(setup_error(
                    instance_id,
                    "cancel",
                    "This installation is no longer current. Refresh its status before cancelling.",
                )),
                Route::Managed => Err(not_ported(instance_id, "cancel-install")),
            }
        }
        _ => match require_route(providers, instance_id, "remove-install", true)? {
            Route::Vendor(_) => Err(setup_error(
                instance_id,
                "remove-install",
                "T3 Code did not install this CLI, so it cannot remove it. Use the vendor's uninstall steps.",
            )),
            Route::Managed => Err(not_ported(instance_id, "remove-install")),
        },
    }
}

/// `ProviderAuthService.getController`: drivers without a sign-in controller refuse every auth
/// request.
pub(crate) fn auth(providers: &Providers, tag: &str, input: &Value) -> Value {
    let instance_id = str_field(input, "instanceId").unwrap_or_default();
    let operation = match tag {
        "provider.auth.start" => "start",
        "provider.auth.respond" => "respond",
        "provider.auth.complete" => "complete",
        "provider.auth.cancel" => "cancel",
        "provider.auth.removeMethod" => "removeMethod",
        "provider.auth.logout" => "logout",
        _ => "subscribe",
    };
    match instance(providers, instance_id) {
        None => setup_error(
            instance_id,
            operation,
            "This provider instance is no longer available.",
        ),
        Some((driver, _))
            if matches!(
                driver.as_str(),
                "codex" | "claudeAgent" | "cursor" | "antigravity" | "acpRegistry"
            ) =>
        {
            not_ported(instance_id, operation)
        }
        Some(_) => setup_error(
            instance_id,
            operation,
            "This provider does not support sign-in in T3 Code.",
        ),
    }
}
