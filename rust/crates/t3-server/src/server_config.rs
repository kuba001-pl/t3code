//! `subscribeServerConfig` / `server.getConfig`: the server config snapshot.
//!
//! Settings and keybindings use the client-side defaults shortcut: a `compactSnapshot` with
//! `sparseSettings` (the non-default keys `settings.json` already stores) and
//! `keybindingsOverridesOnly: true` with no overrides, so the client fills in its own compiled
//! defaults. Providers come from the status caches the Node server wrote
//! (`<home>/caches/<instanceId>.json`); instances never checked are reported as such. Nothing is
//! probed live yet.

use std::path::Path;

use serde_json::{Map, Value, json};

use crate::auth::UploadRoute;
use crate::config::ServerConfig;
use crate::host::assets::upload::MAX_DIRECT_FILE_BYTES;
use crate::host::managed_policy;
use crate::settings_redaction::{self, SettingsClient};
use crate::time;

/// Built-in drivers with a default instance (`builtInDrivers.ts`; acpRegistry has none).
const DEFAULT_INSTANCE_DRIVERS: [&str; 9] = [
    "codex",
    "claudeAgent",
    "cursor",
    "fx",
    "opencode",
    "antigravity",
    "kiro",
    "pi",
    "muse",
];

/// `orderProviderSnapshots`: these first, then by driver, display name and instance id.
const PROVIDER_ORDER: [&str; 7] = [
    "codex",
    "claudeAgent",
    "cursor",
    "opencode",
    "antigravity",
    "fx",
    "kiro",
];

const DEFAULT_DISABLED_DRIVERS: [&str; 7] = [
    "cursor",
    "fx",
    "kiro",
    "muse",
    "pi",
    "opencode",
    "antigravity",
];

/// `PROVIDER_DISPLAY_NAMES`.
pub fn driver_name(driver: &str) -> Option<&'static str> {
    Some(match driver {
        "antigravity" => "Antigravity",
        "codex" => "Codex",
        "claudeAgent" => "Claude",
        "cursor" => "Grok Build",
        "grok" => "Grok Build (legacy ACP)",
        "fx" => "fx",
        "kiro" => "Kiro",
        "muse" => "Muse Code",
        "acpRegistry" => "ACP Registry",
        "pi" => "Pi",
        "opencode" => "OpenCode",
        _ => return None,
    })
}

fn display_name(driver: &str) -> &str {
    driver_name(driver).unwrap_or(driver)
}

/// `settings.json`: the sparse (non-default) settings the Node server persists.
/// A managed policy is laid over it, as Node's `getSettings` does.
pub fn read_settings(path: &Path) -> Map<String, Value> {
    let mut settings = crate::host::settings_file::load(path)
        .map(|file| file.sparse.clone())
        .unwrap_or_default();
    if managed_policy::current().is_some() {
        managed_policy::apply_to(&mut settings);
        crate::host::settings::resolve_text_generation(&mut settings);
    }
    settings
}

/// `resolveProviderInstanceEnabled` / the unconfigured-default rule.
pub fn instance_enabled(instance_id: &str, instance: Option<&Value>) -> bool {
    let Some(instance) = instance else {
        return matches!(instance_id, "codex" | "claudeAgent");
    };
    let driver = instance
        .get("driver")
        .and_then(Value::as_str)
        .unwrap_or(instance_id);
    if driver == "grok" {
        return false;
    }
    let explicit = instance.get("enabled").and_then(Value::as_bool);
    let config = instance
        .get("config")
        .and_then(|config| config.get("enabled"))
        .and_then(Value::as_bool);
    if explicit == Some(false) || config == Some(false) {
        return false;
    }
    explicit
        .or(config)
        .unwrap_or(!DEFAULT_DISABLED_DRIVERS.contains(&driver))
}

/// `resolveProjectProviderInstanceEnabled`: a project's override, else the instance's setting.
pub fn project_instance_enabled(
    settings: &Map<String, Value>,
    project_id: Option<&str>,
    instance_id: &str,
) -> bool {
    let instance = settings
        .get("providerInstances")
        .and_then(|instances| instances.get(instance_id));
    if instance
        .and_then(|i| i.get("driver"))
        .and_then(Value::as_str)
        == Some("grok")
    {
        return false;
    }
    let overridden = project_id.and_then(|project| {
        settings
            .get("projectSettingsOverrides")?
            .get(project)?
            .get("providerInstances")?
            .get(instance_id)?
            .get("enabled")?
            .as_bool()
    });
    overridden.unwrap_or_else(|| instance_enabled(instance_id, instance))
}

pub fn is_default_instance(instance_id: &str) -> bool {
    DEFAULT_INSTANCE_DRIVERS.contains(&instance_id)
}

/// The provider list as stored: each instance's cached status, else its pre-check placeholder.
pub fn read_providers(caches_dir: &Path, settings: &Map<String, Value>) -> Vec<Value> {
    let configured = settings
        .get("providerInstances")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let mut instances: Vec<(String, String)> = DEFAULT_INSTANCE_DRIVERS
        .iter()
        .map(|driver| ((*driver).to_owned(), (*driver).to_owned()))
        .collect();
    for (instance_id, instance) in &configured {
        let driver = instance
            .get("driver")
            .and_then(Value::as_str)
            .unwrap_or(instance_id)
            .to_owned();
        match instances.iter_mut().find(|(id, _)| id == instance_id) {
            Some(existing) => existing.1 = driver,
            None => instances.push((instance_id.clone(), driver)),
        }
    }
    let checked_at = time::now_iso();
    let mut providers: Vec<Value> = instances
        .into_iter()
        .map(|(instance_id, driver)| {
            let instance = configured.get(&instance_id);
            let enabled = instance_enabled(&instance_id, instance);
            let name = instance
                .and_then(|i| i.get("displayName"))
                .and_then(Value::as_str)
                .unwrap_or_else(|| display_name(&driver))
                .to_owned();
            let blocked = managed_policy::disallowed_driver(&driver).or_else(|| {
                let instance = instance.filter(|_| enabled)?;
                crate::provider::secret_references::blocked(settings, instance).or_else(|| {
                    (driver == "codex")
                        .then(|| crate::provider::codex_home::blocked(instance))
                        .flatten()
                })
            });
            if let Some(reason) = blocked {
                let name = instance
                    .and_then(|instance| instance["displayName"].as_str())
                    .map(crate::mcp_oauth::js_trim)
                    .filter(|name| !name.is_empty())
                    .unwrap_or(&driver);
                return unavailable(&instance_id, &driver, name, instance, &reason, &checked_at);
            }
            let cached = std::fs::read_to_string(caches_dir.join(format!("{instance_id}.json")))
                .ok()
                .and_then(|text| serde_json::from_str::<Value>(&text).ok())
                .filter(|cached| {
                    cached.get("instanceId").and_then(Value::as_str) == Some(instance_id.as_str())
                        && cached.get("driver").and_then(Value::as_str) == Some(driver.as_str())
                        && cached.get("enabled").and_then(Value::as_bool) == Some(enabled)
                        && enabled
                });
            match cached {
                Some(mut provider) => {
                    if let Some(object) = provider.as_object_mut() {
                        for key in ["updateState", "workspaceSnapshots", "workspaceRescannedAt"] {
                            object.remove(key);
                        }
                    }
                    provider
                }
                None if unavailable_reason(&driver).is_some() => unavailable(
                    &instance_id,
                    &driver,
                    &name,
                    instance,
                    &unavailable_reason(&driver).unwrap_or_default(),
                    &checked_at,
                ),
                None => {
                    let mut provider =
                        placeholder(&instance_id, &driver, &name, enabled, &checked_at);
                    crate::provider::status::apply_placeholder(&mut provider, &driver, instance);
                    provider
                }
            }
        })
        .collect();
    providers.sort_by(|left, right| {
        let key = |p: &Value| {
            let driver = p
                .get("driver")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned();
            let rank = PROVIDER_ORDER
                .iter()
                .position(|d| *d == driver)
                .unwrap_or(PROVIDER_ORDER.len());
            let name = p
                .get("displayName")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned();
            let id = p
                .get("instanceId")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned();
            (rank, driver, name, id)
        };
        key(left).cmp(&key(right))
    });
    crate::provider::maintenance_runner::apply_update_states(&mut providers);
    providers
}

/// Drivers this build does not run: Node builds no driver for them.
fn unavailable_reason(driver: &str) -> Option<String> {
    const REGISTERED: [&str; 10] = [
        "codex",
        "claudeAgent",
        "cursor",
        "opencode",
        "antigravity",
        "fx",
        "kiro",
        "muse",
        "pi",
        "acpRegistry",
    ];
    if driver == "grok" {
        return Some(
            "The legacy Grok Build ACP integration was retired. You can read existing threads and start new work with Grok Build."
                .into(),
        );
    }
    (!REGISTERED.contains(&driver))
        .then(|| format!("Driver '{driver}' is not registered in this build."))
}

/// `buildUnavailableProviderSnapshot`: no driver ran, so setup and presentation stay unknown.
fn unavailable(
    instance_id: &str,
    driver: &str,
    name: &str,
    instance: Option<&Value>,
    reason: &str,
    checked_at: &str,
) -> Value {
    let mut provider = json!({
        "displayName": name,
        "enabled": false,
        "installed": false,
        "version": null,
        "status": "disabled",
        "auth": {"status": "unknown"},
        "checkedAt": checked_at,
        "message": reason,
        "models": [],
        "slashCommands": [],
        "skills": [],
        "instanceId": instance_id,
    });
    if let Some(color) = instance
        .and_then(|instance| instance.get("accentColor"))
        .and_then(Value::as_str)
        .filter(|color| !color.is_empty())
    {
        provider["accentColor"] = json!(color);
    }
    provider["driver"] = json!(driver);
    provider["availability"] = json!("unavailable");
    provider["unavailableReason"] = json!(reason);
    provider
}

/// `buildServerProvider` before the first status check.
fn placeholder(
    instance_id: &str,
    driver: &str,
    name: &str,
    enabled: bool,
    checked_at: &str,
) -> Value {
    // `buildInitial…ProviderSnapshot`: these drivers count as installed until the check says else.
    let checking = match driver {
        "fx" => Some(("fx", true)),
        "kiro" => Some(("Kiro", true)),
        "pi" => Some(("Pi", true)),
        "muse" => Some(("Muse Code", false)),
        _ => None,
    };
    let message = match checking {
        _ if !enabled => format!("{name} is disabled in T3 Code settings."),
        Some((name, _)) => format!("Checking {name} CLI availability..."),
        None => format!("{name} provider status has not been checked in this session yet."),
    };
    let mut provider = json!({
        "instanceId": instance_id,
        "driver": driver,
        "displayName": name,
        "enabled": enabled,
        "installed": enabled && checking.is_some_and(|(_, installed)| installed),
        "version": null,
        "status": if enabled { "warning" } else { "disabled" },
        "auth": {"status": "unknown"},
        "setup": {"canAuthenticate": false, "canInstall": false},
        "checkedAt": checked_at,
        "message": message,
        "models": [],
        "slashCommands": [],
        "skills": [],
    });
    crate::provider::status::apply_presentation(&mut provider, instance_id, driver);
    provider
}

pub struct ConfigInputs<'a> {
    pub config: &'a ServerConfig,
    pub descriptor: Value,
    pub auth_descriptor: &'a Value,
    pub client: SettingsClient,
    pub upload_route: UploadRoute,
    /// `ManagedProjectFolders.scratchRoot`, absent while threads without a project are off.
    pub scratch_root: Option<String>,
    pub found: crate::discovery::Found,
    pub last_stall: Option<Value>,
}

/// `FeatureFlags` from `T3CODE_FEATURE_FLAGS` (`name[=value],...`; a bare name is on).
#[derive(Default)]
struct ServerFlags {
    secret_providers: bool,
    tanstack_source: bool,
    github_app_client_id: Option<String>,
}

fn server_flags() -> &'static ServerFlags {
    static FLAGS: std::sync::OnceLock<ServerFlags> = std::sync::OnceLock::new();
    FLAGS.get_or_init(|| {
        parse_flags(&std::env::var("T3CODE_FEATURE_FLAGS").unwrap_or_default()).unwrap_or_default()
    })
}

/// `None` for a list with a value that is not a boolean: Node ignores all of it.
fn parse_flags(list: &str) -> Option<ServerFlags> {
    let flags: std::collections::HashMap<&str, &str> = list
        .split(',')
        .map(|entry| entry.split_once('=').unwrap_or((entry, "true")))
        .map(|(name, value)| (name.trim(), value.trim()))
        .collect();
    let boolean = |name: &str| match flags.get(name) {
        None => Some(false),
        Some(&("true" | "yes" | "on" | "1" | "y")) => Some(true),
        Some(&("false" | "no" | "off" | "0" | "n")) => Some(false),
        Some(_) => None,
    };
    Some(ServerFlags {
        secret_providers: boolean("secret_providers")?,
        tanstack_source: boolean("tanstack_source")?,
        github_app_client_id: flags
            .get("github_app_client_id")
            .filter(|id| !id.is_empty())
            .map(|id| (*id).to_owned()),
    })
}

/// The public client ID of the T3 Code for GitHub app; without one its sign-in is off.
pub fn github_app_client_id() -> Option<String> {
    server_flags().github_app_client_id.clone()
}

fn server_feature_flags() -> Value {
    let flags = server_flags();
    json!({"secretProviders": flags.secret_providers, "tanstackSource": flags.tanstack_source})
}

/// The config snapshot. `compact` selects the defaults shortcut (`compactSnapshot`), which every
/// client that sends `sparseSettings`/`keybindingsOverridesOnly` can decode.
pub fn build_config(inputs: &ConfigInputs<'_>, compact: bool) -> Value {
    let config = inputs.config;
    let settings = read_settings(&config.settings_path());
    let providers = read_providers(&config.caches_dir(), &settings);
    let mut object = Map::new();
    let mut environment = inputs.descriptor.clone();
    if inputs.upload_route != UploadRoute::Capped {
        let files = &mut environment["capabilities"]["fileAttachments"];
        files["maxUploadBytes"] = json!(MAX_DIRECT_FILE_BYTES);
        if inputs.upload_route == UploadRoute::Tailscale {
            files["tailscalePeer"] = json!(true);
        }
    }
    object.insert("environment".into(), environment);
    object.insert("auth".into(), inputs.auth_descriptor.clone());
    object.insert("cwd".into(), json!(config.cwd.display().to_string()));
    if let Some(host) = crate::environment::hostname() {
        object.insert("hostname".into(), json!(host));
    }
    object.insert(
        "keybindingsConfigPath".into(),
        json!(config.keybindings_path().display().to_string()),
    );
    let loaded = crate::host::keybindings::load(&config.keybindings_path());
    object.insert("keybindings".into(), loaded.keybindings);
    if compact {
        object.insert("keybindingsOverridesOnly".into(), json!(true));
    }
    object.insert("issues".into(), loaded.issues);
    object.insert("providers".into(), Value::from(providers));
    let editors = crate::workspace::editor::available_editors();
    object.insert("availableEditors".into(), json!(editors.editors));
    object.insert(
        "remoteOpenTargets".into(),
        json!(inputs.found.remote_open_targets),
    );
    object.insert(
        "directEndpoints".into(),
        json!(inputs.found.direct_endpoints),
    );
    object.insert(
        "observability".into(),
        config.observability.describe(&config.logs_dir()),
    );
    // The decoded effective settings (`ServerSettingsService.getSettings`), not the sparse file.
    let effective =
        crate::host::settings::SettingsStore::new(config.settings_path(), config.secrets_dir())
            .get();
    let settings = settings_redaction::redact(&effective, inputs.client);
    if compact {
        object.insert(
            "sparseSettings".into(),
            Value::Object(crate::host::settings::encode_sparse(&settings)),
        );
    } else {
        object.insert("settings".into(), Value::Object(settings));
    }
    if let Some(policy) = managed_policy::current() {
        object.insert("managedPolicy".into(), policy.summary.clone());
    }
    // Feature advertisements this server honours, in the order of the `ServerConfig` contract.
    let honours = |object: &mut Map<String, Value>, names: &[&str]| {
        for name in names {
            object.insert((*name).into(), json!(true));
        }
    };
    honours(
        &mut object,
        &[
            "shellResumeCompletionMarker",
            "shellThreadFamilies",
            "threadLinkMetadata",
            "shellOlderSettled",
        ],
    );
    if let Some(kind) = editors.reveal_kind {
        object.insert("shellRevealInFileManager".into(), json!(true));
        object.insert("shellRevealInFileManagerKind".into(), json!(kind));
    }
    honours(
        &mut object,
        &[
            "threadResumeCompletionMarker",
            // Cold thread opens go socket-only: `subscribeThread` answers with a full snapshot.
            "threadSnapshotPagination",
            "threadFind",
            "threadFindProgressive",
            "threadFindServerSkills",
        ],
    );
    object.insert("featureFlags".into(), server_feature_flags());
    honours(
        &mut object,
        &[
            "secretProviderSettings",
            "secretReferences",
            "secretRequestReferences",
        ],
    );
    if let Some(root) = &inputs.scratch_root {
        object.insert("scratchWorkspaceRoot".into(), json!(root));
    }
    object.insert(
        "newProjectsRoot".into(),
        json!(config.base_dir.join("projects").display().to_string()),
    );
    if let Some(stall) = &inputs.last_stall {
        object.insert("lastEventLoopStall".into(), stall.clone());
    }
    object.insert("serverTime".into(), json!(time::now_iso()));
    Value::Object(object)
}

/// The first `subscribeServerConfig` event for a subscriber's flags.
pub fn first_event(inputs: &ConfigInputs<'_>, flags: &Value) -> Value {
    let compact = flags.get("sparseSettings") == Some(&json!(true))
        || flags.get("keybindingsOverridesOnly") == Some(&json!(true));
    let config = build_config(inputs, compact);
    json!({
        "version": 1,
        "type": if compact { "compactSnapshot" } else { "snapshot" },
        "config": config,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unconfigured_instances_follow_driver_defaults() {
        let providers = read_providers(Path::new("/nonexistent"), &Map::new());
        let ids: Vec<&str> = providers
            .iter()
            .map(|p| p["instanceId"].as_str().unwrap())
            .collect();
        assert_eq!(
            ids,
            [
                "codex",
                "claudeAgent",
                "cursor",
                "opencode",
                "antigravity",
                "fx",
                "kiro",
                "muse",
                "pi"
            ]
        );
        assert_eq!(providers[0]["status"], "warning");
        assert_eq!(providers[0]["installed"], false);
        assert_eq!(providers[2]["status"], "disabled");
        assert_eq!(
            providers[2]["message"],
            "Grok Build is disabled in T3 Code settings."
        );
    }
}
