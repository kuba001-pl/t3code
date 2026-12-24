//! The project reads (`toolkits/project/handlers.ts`): `t3_project_list`, `t3_project_read`,
//! and the project-scoped settings a launch or a project answer uses.

use serde_json::{Map, Value, json};

use super::access;
use super::{failure, ok};
use crate::SharedState;
use crate::mcp::{Caller, ToolResult};
use crate::orchestration::str_field;
use crate::server_config;

const DEFAULT_PAGE: usize = 20;

/// `resolveProjectSettings` for the keys MCP reads. `fallbackModelSelection` only matters once a
/// provider reports an exhausted usage window, which this server does not track.
pub(crate) struct ProjectSettings {
    pub default_model_selection: Value,
    /// The project, not the environment, picked the default model.
    pub model_from_project: bool,
    pub default_runtime_mode: String,
    pub default_thread_env_mode: Option<String>,
    pub new_worktrees_start_from_origin: bool,
    pub auto_pull: bool,
}

fn custom_model_slugs(config: &Value) -> Vec<&str> {
    config["customModels"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|entry| entry.as_str().or_else(|| str_field(entry, "slug")))
        .collect()
}

pub(crate) fn resolve_project_settings(
    settings: &Map<String, Value>,
    project_id: &str,
    project: &Value,
) -> ProjectSettings {
    let get = |key: &str| settings.get(key).cloned().unwrap_or(Value::Null);
    let mut resolved = ProjectSettings {
        default_model_selection: get("defaultModelSelection"),
        model_from_project: false,
        default_runtime_mode: get("defaultRuntimeMode")
            .as_str()
            .unwrap_or("full-access")
            .to_owned(),
        default_thread_env_mode: get("defaultThreadEnvMode").as_str().map(str::to_owned),
        new_worktrees_start_from_origin: get("newWorktreesStartFromOrigin")
            .as_bool()
            .unwrap_or(true),
        auto_pull: get("defaultAutoPull").as_bool().unwrap_or(false),
    };
    let stored = settings
        .get("projectSettingsOverrides")
        .and_then(|o| o.get(project_id))
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    // Legacy project fields apply only until folded into overrides.
    let mut overrides = Map::new();
    if settings.get("projectSettingsFolded") != Some(&json!(true)) {
        for key in ["defaultModelSelection", "defaultThreadEnvMode"] {
            if !project[key].is_null() {
                overrides.insert(key.into(), project[key].clone());
            }
        }
    }
    overrides.extend(stored);
    if let Some(selection) = overrides.get("defaultModelSelection") {
        // A disabled instance or a hidden model would silently pick a model nobody chose.
        let usable = selection.is_null() || {
            let instance = str_field(selection, "instanceId").unwrap_or_default();
            let model = str_field(selection, "model").unwrap_or_default();
            let hidden = settings
                .get("providerModelPreferences")
                .and_then(|p| p[instance]["hiddenModels"].as_array())
                .is_some_and(|h| h.iter().any(|m| m == model));
            let custom = settings
                .get("providerInstances")
                .is_some_and(|p| custom_model_slugs(&p[instance]["config"]).contains(&model));
            server_config::project_instance_enabled(settings, Some(project_id), instance)
                && (!hidden || custom)
        };
        if usable {
            resolved.default_model_selection = selection.clone();
            resolved.model_from_project = true;
        }
    }
    if let Some(mode) = overrides.get("defaultRuntimeMode").and_then(Value::as_str) {
        resolved.default_runtime_mode = mode.to_owned();
    }
    if let Some(mode) = overrides.get("defaultThreadEnvMode") {
        resolved.default_thread_env_mode = mode.as_str().map(str::to_owned);
    }
    if let Some(origin) = overrides
        .get("newWorktreesStartFromOrigin")
        .and_then(Value::as_bool)
    {
        resolved.new_worktrees_start_from_origin = origin;
    }
    if let Some(pull) = overrides.get("defaultAutoPull").and_then(Value::as_bool) {
        resolved.auto_pull = pull;
    }
    resolved
}

/// `resolveProjectScripts`.
fn project_scripts(settings: &Map<String, Value>, project_id: &str, scripts: &Value) -> Value {
    let defaults = settings
        .get("defaultProjectScripts")
        .cloned()
        .unwrap_or_else(|| json!([]));
    if let Some(scripts) = settings
        .get("projectSettingsOverrides")
        .and_then(|o| o.get(project_id))
        .and_then(|o| o.get("defaultProjectScripts"))
    {
        return scripts.clone();
    }
    if settings.get("projectSettingsFolded") == Some(&json!(true)) {
        return defaults;
    }
    match settings
        .get("projectScriptOverrides")
        .and_then(|o| o.get(project_id))
    {
        Some(Value::Null) => defaults,
        Some(legacy) => legacy.clone(),
        None if scripts.as_array().is_some_and(|s| !s.is_empty()) => scripts.clone(),
        None => defaults,
    }
}

/// `withSavedProjectSettings`: the default model, scripts and auto-pull the settings hold.
pub(super) fn with_saved_settings(settings: &Map<String, Value>, mut project: Value) -> Value {
    let id = str_field(&project, "id").unwrap_or_default().to_owned();
    let resolved = resolve_project_settings(settings, &id, &project);
    project["defaultModelSelection"] = if resolved.model_from_project {
        resolved.default_model_selection
    } else {
        Value::Null
    };
    project["scripts"] = project_scripts(settings, &id, &project["scripts"]);
    project["autoPull"] = json!(resolved.auto_pull);
    project
}

/// `ProjectService.hydrate`, with the repository identity and favicon resolved from the checkout.
pub(crate) async fn hydrate(row: Value) -> Value {
    let identity = match str_field(&row, "workspaceRoot") {
        Some(root) => crate::forge::identity::resolve(root).await,
        None => None,
    };
    let favicon = match (&row["faviconPath"], str_field(&row, "workspaceRoot")) {
        (Value::Null, Some(root)) => crate::host::assets::favicon::resolve_path(root, None)
            .ok()
            .flatten()
            .map_or(Value::Null, Value::String),
        (stored, _) => stored.clone(),
    };
    json!({
        "id": row["projectId"],
        "title": row["title"],
        "workspaceRoot": row["workspaceRoot"],
        "repositoryIdentity": identity,
        "faviconPath": favicon,
        "projectIcon": row["projectIcon"],
        "defaultModelSelection": row["defaultModelSelection"],
        "defaultThreadEnvMode": row["defaultThreadEnvMode"],
        "autoPull": row["autoPull"],
        "scripts": row["scripts"],
        "trackedFolders": row["trackedFolders"],
        "pinnedAt": row["pinnedAt"],
        "archivedAt": row["archivedAt"],
        "createdAt": row["createdAt"],
        "updatedAt": row["updatedAt"],
        "deletedAt": row["deletedAt"],
    })
}

/// A live project's stored row (`ProjectStore.get`).
pub(super) async fn project_row(
    state: &SharedState,
    project_id: &str,
) -> Result<Option<Value>, Value> {
    crate::workspace::folder_sync::sync(&state.orchestrator.engine, project_id);
    let id = project_id.to_owned();
    state
        .read(move |connection| crate::orchestration::runtime::read_project_row(connection, &id))
        .await
        .map(|row| row.filter(|p| p["deletedAt"].is_null()))
        .map_err(|_| access::unavailable())
}

/// `access`: a caller that may control threads.
async fn reader(state: &SharedState, caller: &Caller) -> Result<(), Value> {
    access::read_caller(state, caller).await.map(|_| ())
}

pub async fn list(state: &SharedState, caller: &Caller, args: &Value) -> ToolResult {
    reader(state, caller).await?;
    let cursor = args["cursor"].as_u64().unwrap_or(0) as usize;
    let limit = args["limit"].as_u64().map_or(DEFAULT_PAGE, |l| l as usize);
    let ids: Vec<String> = state
        .read(|connection| {
            let mut statement = connection.prepare(
                "SELECT project_id FROM projection_projects WHERE deleted_at IS NULL
                 ORDER BY created_at ASC, project_id ASC",
            )?;
            statement
                .query_map([], |row| row.get(0))?
                .collect::<rusqlite::Result<Vec<String>>>()
        })
        .await
        .map_err(|_| access::unavailable())?;
    let settings = server_config::read_settings(&state.config.settings_path());
    let mut projects = Vec::new();
    for id in ids.iter().skip(cursor).take(limit) {
        if let Some(row) = project_row(state, id).await? {
            projects.push(with_saved_settings(&settings, hydrate(row).await));
        }
    }
    let next = cursor + limit;
    ok(json!({
        "projects": projects,
        "nextCursor": if next < ids.len() { json!(next) } else { Value::Null },
    }))
}

pub async fn read(state: &SharedState, caller: &Caller, args: &Value) -> ToolResult {
    reader(state, caller).await?;
    let project_id = str_field(args, "projectId").unwrap_or_default();
    let Some(row) = project_row(state, project_id).await? else {
        return Err(failure("invalid_request", "The project was not found."));
    };
    let settings = server_config::read_settings(&state.config.settings_path());
    ok(with_saved_settings(&settings, hydrate(row).await))
}
