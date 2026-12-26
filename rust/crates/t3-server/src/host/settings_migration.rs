//! What older versions kept elsewhere (`migrateLegacyProviderSettings`, `foldLegacyProjectSettings`
//! and `migrateLegacySourceControlSettings` in `serverSettings.ts`).

use std::collections::HashSet;
use std::path::Path;

use base64::Engine;
use serde_json::{Map, Value, json};

use super::settings_file::Legacy;
use super::settings_patch;
use crate::server_config::instance_enabled;
use crate::settings_redaction::SECRET_REDACTED;

/// Drivers that are off by default, and stay on for people who already used them.
const HISTORY_RESTORED_DRIVERS: [&str; 2] = ["cursor", "opencode"];

fn open(database: &Path) -> rusqlite::Result<rusqlite::Connection> {
    rusqlite::Connection::open_with_flags(
        database,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
}

/// The `cursor` and `opencode` provider and instance names threads ran on.
#[derive(Default)]
pub struct ProviderHistory {
    providers: HashSet<String>,
    instances: HashSet<String>,
}

pub fn read_provider_history(database: &Path) -> rusqlite::Result<ProviderHistory> {
    let connection = open(database)?;
    let mut statement = connection.prepare(
        "SELECT DISTINCT provider_name, provider_instance_id FROM projection_thread_sessions
         WHERE provider_name IN ('cursor', 'opencode')
         UNION
         SELECT DISTINCT provider_name, provider_instance_id FROM provider_session_runtime
         WHERE provider_name IN ('cursor', 'opencode')",
    )?;
    let mut history = ProviderHistory::default();
    let mut rows = statement.query([])?;
    while let Some(row) = rows.next()? {
        let provider: String = row.get(0)?;
        let instance: Option<String> = row.get(1)?;
        history
            .instances
            .insert(instance.unwrap_or_else(|| provider.clone()));
        history.providers.insert(provider);
    }
    Ok(history)
}

fn is_driver_kind(name: &str) -> bool {
    name.len() <= 64
        && name.starts_with(|first: char| first.is_ascii_alphabetic())
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-'))
}

/// `migrateLegacyProviderSettings`: the settings once kept per driver become default instances.
pub fn move_providers(
    settings: &mut Map<String, Value>,
    legacy: &Map<String, Value>,
    history: &ProviderHistory,
) {
    let mut instances = settings
        .get("providerInstances")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    for (id, instance) in &mut instances {
        let restored = instance["driver"]
            .as_str()
            .is_some_and(|driver| HISTORY_RESTORED_DRIVERS.contains(&driver));
        if instance.get("enabled").is_none() && restored && history.instances.contains(id) {
            instance["enabled"] = json!(true);
        }
    }
    let mut entries = legacy.clone();
    for driver in HISTORY_RESTORED_DRIVERS {
        entries.entry(driver).or_insert_with(|| json!({}));
    }
    for (driver, entry) in entries {
        let Value::Object(mut config) = entry else {
            continue;
        };
        if !is_driver_kind(&driver) {
            continue;
        }
        let explicit = config
            .shift_remove("enabled")
            .and_then(|enabled| enabled.as_bool());
        if let Some(existing) = instances.get_mut(&driver) {
            // Older builds saved enabled-only default instances and read their config from here.
            if existing.get("config").is_none()
                && existing["driver"] == driver.as_str()
                && !config.is_empty()
            {
                existing["config"] = Value::Object(config);
            }
            continue;
        }
        let used = HISTORY_RESTORED_DRIVERS.contains(&driver.as_str())
            && history.providers.contains(&driver);
        let enabled = explicit.or(used.then_some(true));
        let default = instance_enabled(&driver, Some(&json!({"driver": driver})));
        if config.is_empty() && enabled.is_none_or(|enabled| enabled == default) {
            continue;
        }
        let mut instance = json!({"driver": driver});
        if let Some(enabled) = enabled {
            instance["enabled"] = json!(enabled);
        }
        instance["config"] = Value::Object(config);
        instances.insert(driver, instance);
    }
    settings.insert("providerInstances".into(), Value::Object(instances));
}

fn encode(value: &str) -> String {
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(value)
}

/// The secrets whose stored names change with the Bitbucket and GitHub settings, as `(from, to)`.
pub fn source_control_moves(
    settings: &Map<String, Value>,
    legacy: &Legacy,
) -> Vec<(String, String)> {
    let mut moves = Vec::new();
    let new_name =
        |kind: &str, field: &str| format!("source-control-{}-{}", encode(kind), encode(field));
    let absent = |kind: &str| settings["sourceControlHosts"].get(kind).is_none();
    if let Some(bitbucket) = legacy.bitbucket.as_ref().filter(|_| absent("bitbucket")) {
        for (field, from) in [
            ("accessToken", "bitbucket-access-token"),
            ("apiToken", "bitbucket-api-token"),
        ] {
            if bitbucket[field] == SECRET_REDACTED {
                moves.push((from.to_owned(), new_name("bitbucket", field)));
            }
        }
    }
    if let Some(github) = legacy.github.as_ref().filter(|_| absent("github")) {
        for (host, value) in github["tokens"].as_object().into_iter().flatten() {
            if value == SECRET_REDACTED {
                let host = encode(&crate::mcp_oauth::js_trim(host).to_lowercase());
                moves.push((
                    format!("github-token-{host}"),
                    format!("{}-{host}", new_name("github", "tokens")),
                ));
            }
        }
    }
    moves
}

pub fn move_source_control(settings: &mut Map<String, Value>, legacy: &Legacy) {
    let Some(Value::Object(hosts)) = settings.get_mut("sourceControlHosts") else {
        return;
    };
    for (kind, fields) in [("bitbucket", &legacy.bitbucket), ("github", &legacy.github)] {
        if let Some(fields) = fields {
            hosts.entry(kind).or_insert_with(|| fields.clone());
        }
    }
}

/// `migrateProviderDisplayNames`: older builds named these providers "Cursor" and "Grok"; the
/// flag is saved with the next write so the rename happens once.
pub fn rename_providers(settings: &mut Map<String, Value>) {
    if settings.get("providerDisplayNamesMigrated") == Some(&Value::Bool(true)) {
        return;
    }
    if let Some(Value::Object(instances)) = settings.get_mut("providerInstances") {
        for instance in instances.values_mut() {
            let renamed = match (
                instance["driver"].as_str(),
                instance["displayName"].as_str(),
            ) {
                (Some("cursor"), Some("Cursor")) => "Grok Build",
                (Some("grok"), Some("Grok")) => "Grok Build (legacy ACP)",
                _ => continue,
            };
            instance["displayName"] = json!(renamed);
        }
    }
    settings.insert("providerDisplayNamesMigrated".into(), json!(true));
}

/// A `projection_projects` row's legacy per-project settings (`LegacyProjectSettingsRow`).
pub struct ProjectRow {
    project_id: String,
    default_model_selection: Option<String>,
    default_thread_env_mode: Option<String>,
    auto_pull: i64,
    scripts: String,
}

pub fn read_project_rows(database: &Path) -> rusqlite::Result<Vec<ProjectRow>> {
    let connection = open(database)?;
    let mut statement = connection.prepare(
        "SELECT project_id, default_model_selection_json, default_thread_env_mode, auto_pull,
           scripts_json
         FROM projection_projects WHERE deleted_at IS NULL",
    )?;
    statement
        .query_map([], |row| {
            Ok(ProjectRow {
                project_id: row.get(0)?,
                default_model_selection: row.get(1)?,
                default_thread_env_mode: row.get(2)?,
                auto_pull: row.get(3)?,
                scripts: row.get(4)?,
            })
        })?
        .collect()
}

/// `ModelSelection` decoding of a stored JSON selection (`provider` names the instance on old rows).
pub fn decode_model_selection(text: &str) -> Option<Value> {
    let raw: Map<String, Value> = serde_json::from_str(text).ok()?;
    let instance_id = match raw.get("instanceId") {
        Some(Value::String(id)) => id.clone(),
        Some(_) => return None,
        None => raw.get("provider")?.as_str()?.to_owned(),
    };
    let instance_id = instance_id.trim();
    let model = raw.get("model")?.as_str()?.trim();
    // `ProviderInstanceId` is a slug.
    let is_slug = instance_id.len() <= 64
        && instance_id.starts_with(|first: char| first.is_ascii_alphabetic())
        && (instance_id.bytes()).all(|byte| byte.is_ascii_alphanumeric() || b"_-".contains(&byte));
    if !is_slug || model.is_empty() {
        return None;
    }
    let mut selection = json!({"instanceId": instance_id, "model": model});
    match raw.get("options") {
        None | Some(Value::Null) => {}
        Some(options) => {
            let mut options = options.clone();
            crate::mcp::legacy_options_to_array(&mut options);
            selection["options"] = option_selections(&options)?;
        }
    }
    Some(selection)
}

/// `Schema.Array(ProviderOptionSelection)`.
fn option_selections(options: &Value) -> Option<Value> {
    let text = |value: &Value| {
        let text = value.as_str()?.trim();
        (!text.is_empty()).then(|| Value::from(text))
    };
    let selection = |option: &Value| {
        let value = &option["value"];
        let value = value.as_bool().map(Value::from).or_else(|| text(value))?;
        Some(json!({"id": text(&option["id"])?, "value": value}))
    };
    let selections: Option<Vec<Value>> = options.as_array()?.iter().map(selection).collect();
    selections.map(Value::from)
}

/// `Schema.Array(ProjectScript)` decoding of a stored scripts list, reduced to its shape.
fn decode_project_scripts(text: &str) -> Option<Vec<Value>> {
    let scripts: Vec<Value> = serde_json::from_str(text).ok()?;
    scripts.iter().all(Value::is_object).then_some(scripts)
}

/// `foldLegacyProjectSettings`: per-project choices kept in the legacy maps and project rows move
/// into `projectSettingsOverrides` once; `projectSettingsFolded` keeps a restart from undoing
/// later UI resets. Returns whether anything changed.
pub fn fold_project_settings(settings: &mut Map<String, Value>, rows: &[ProjectRow]) -> bool {
    if settings.get("projectSettingsFolded") == Some(&Value::Bool(true)) {
        return false;
    }
    let legacy = |key: &str| settings[key].as_object().cloned().unwrap_or_default();
    let browser_access = legacy("projectAgentBrowserAccessOverrides");
    let auto_pull = legacy("projectAutoPullOverrides");
    let scripts = legacy("projectScriptOverrides");
    if rows.is_empty() && browser_access.is_empty() && auto_pull.is_empty() && scripts.is_empty() {
        return false;
    }
    let mut entries = settings
        .get("projectSettingsOverrides")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let mut set = |project_id: &str, key: &str, value: Value| {
        let entry = entries
            .entry(project_id.to_owned())
            .or_insert_with(|| json!({}));
        if let Some(entry) = entry.as_object_mut()
            && !entry.contains_key(key)
        {
            entry.insert(key.to_owned(), value);
        }
    };
    for (project_id, value) in browser_access {
        set(&project_id, "enableAgentBrowserAccess", value);
    }
    for (project_id, value) in auto_pull {
        set(&project_id, "defaultAutoPull", value);
    }
    // A stored null resets to machine defaults, so the project's aggregate scripts must not resurface.
    let mut reset_scripts = HashSet::new();
    for (project_id, value) in scripts {
        if value.is_null() {
            reset_scripts.insert(project_id);
        } else {
            set(&project_id, "defaultProjectScripts", value);
        }
    }
    for row in rows {
        if let Some(model) =
            decode_model_selection(row.default_model_selection.as_deref().unwrap_or("null"))
        {
            set(&row.project_id, "defaultModelSelection", model);
        }
        if let Some(mode @ ("local" | "worktree")) = row.default_thread_env_mode.as_deref() {
            set(&row.project_id, "defaultThreadEnvMode", json!(mode));
        }
        if row.auto_pull == 1 {
            set(&row.project_id, "defaultAutoPull", json!(true));
        }
        if let Some(scripts) = decode_project_scripts(&row.scripts)
            && !scripts.is_empty()
            && !reset_scripts.contains(&row.project_id)
        {
            set(
                &row.project_id,
                "defaultProjectScripts",
                Value::Array(scripts),
            );
        }
    }
    entries.retain(|_, entry| entry.as_object().is_some_and(|e| !e.is_empty()));
    settings.insert("projectSettingsOverrides".into(), Value::Object(entries));
    settings.insert("projectSettingsFolded".into(), json!(true));
    settings_patch::derive_legacy_project_overrides(settings);
    true
}
