//! `tools.list` (`ws.ts` + `mcp/resolveAgentTools.ts` `listAgentTools`): the MCP servers and skills
//! a thread's sessions get (or a new thread in a project), project and thread switches applied.
//! Skills come from the providers' last scans; a thread's folder is not rescanned here.

use std::collections::HashMap;

use serde_json::{Map, Value, json};

use crate::SharedState;

fn skill_disabled(disabled: &[String], name: &str) -> bool {
    let lowered = name.to_lowercase();
    disabled.iter().any(|entry| entry.to_lowercase() == lowered)
}

fn string_list(value: Option<&Value>) -> Vec<String> {
    value
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

/// `mergeProjectDisabledSkills`.
pub(crate) fn merge_disabled_skills(
    environment: &[String],
    project: Option<&Map<String, Value>>,
) -> Vec<String> {
    let Some(project) = project else {
        return environment.to_vec();
    };
    let mut disabled: Vec<(String, String)> = environment
        .iter()
        .map(|name| (name.to_lowercase(), name.clone()))
        .collect();
    for (name, off) in project {
        let key = name.to_lowercase();
        if off.as_bool() == Some(true) {
            if !disabled.iter().any(|(k, _)| *k == key) {
                disabled.push((key, name.clone()));
            }
        } else {
            disabled.retain(|(k, _)| *k != key);
        }
    }
    let mut names: Vec<String> = disabled.into_iter().map(|(_, name)| name).collect();
    names.sort();
    names
}

/// `mergeProjectMcpServers`.
pub(crate) fn merge_mcp_servers(
    environment: &Map<String, Value>,
    project: Option<&Map<String, Value>>,
) -> Map<String, Value> {
    let mut merged = environment.clone();
    for (name, entry) in project.into_iter().flatten() {
        let enabled = entry.get("enabled").cloned().unwrap_or(json!(true));
        if let Some(transport) = entry.get("transport") {
            merged.insert(
                name.clone(),
                json!({"enabled": enabled, "transport": transport}),
            );
        } else if let Some(inherited) = environment.get(name) {
            let mut server = inherited.clone();
            server["enabled"] = enabled;
            merged.insert(name.clone(), server);
        }
    }
    merged
}

/// `resolveAgentTools(...).servers.find(name)`: the server a thread's agents get under `name`,
/// when it is switched on for them.
pub(crate) fn agent_server(
    settings: &Map<String, Value>,
    project_id: Option<&str>,
    overrides: Option<&Value>,
    name: &str,
) -> Option<Value> {
    let empty = Map::new();
    let environment = settings
        .get("mcpServers")
        .and_then(Value::as_object)
        .unwrap_or(&empty);
    let project = project_id
        .and_then(|id| {
            settings
                .get("projectSettingsOverrides")?
                .get(id)?
                .get("mcpServers")
        })
        .and_then(Value::as_object);
    let server = merge_mcp_servers(environment, project).remove(name)?;
    let enabled = overrides
        .and_then(|o| o.get("mcpServers")?.get(name).cloned())
        .unwrap_or_else(|| server.get("enabled").cloned().unwrap_or(json!(true)));
    (enabled == json!(true)).then(|| server["transport"].clone())
}

pub(crate) fn transport_summary(transport: &Value) -> String {
    if transport["type"] == "stdio" {
        std::iter::once(transport["command"].as_str().unwrap_or_default())
            .chain(
                transport["args"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(Value::as_str),
            )
            .collect::<Vec<_>>()
            .join(" ")
    } else {
        transport["url"].as_str().unwrap_or_default().to_owned()
    }
}

fn by_name(a: &Value, b: &Value) -> std::cmp::Ordering {
    crate::workspace::entries::locale_compare(
        a["name"].as_str().unwrap_or_default(),
        b["name"].as_str().unwrap_or_default(),
    )
}

/// `listAgentTools`.
pub fn list_agent_tools(
    settings: &Map<String, Value>,
    project_id: Option<&str>,
    overrides: Option<&Value>,
    providers: &[Value],
    cwd: Option<&str>,
) -> Value {
    let empty = Map::new();
    let environment_servers = settings
        .get("mcpServers")
        .and_then(Value::as_object)
        .unwrap_or(&empty);
    let environment_skills = string_list(settings.get("disabledSkills"));
    let project_entry = project_id.and_then(|id| settings.get("projectSettingsOverrides")?.get(id));
    let project_servers = project_entry
        .and_then(|e| e.get("mcpServers"))
        .and_then(Value::as_object);
    let project_skills = project_entry
        .and_then(|e| e.get("disabledSkills"))
        .and_then(Value::as_object);
    let servers = merge_mcp_servers(environment_servers, project_servers);
    let project_disabled = merge_disabled_skills(&environment_skills, project_skills);
    let thread_servers = overrides
        .and_then(|o| o.get("mcpServers"))
        .and_then(Value::as_object);
    let thread_skills: Option<Map<String, Value>> = overrides
        .and_then(|o| o.get("skills"))
        .and_then(Value::as_object)
        .filter(|skills| !skills.is_empty())
        .map(|skills| {
            skills
                .iter()
                .map(|(name, on)| (name.clone(), json!(on.as_bool() != Some(true))))
                .collect()
        });
    let effective_disabled = merge_disabled_skills(&project_disabled, thread_skills.as_ref());
    let mut mcp_servers: Vec<Value> = servers
        .iter()
        .map(|(name, server)| {
            let own = project_servers.is_some_and(|p| p.contains_key(name));
            let defined_by = if own
                && project_servers
                    .and_then(|p| p.get(name))
                    .and_then(|e| e.get("transport"))
                    .is_some()
            {
                "project"
            } else {
                "settings"
            };
            let settings_enabled = server.get("enabled").cloned().unwrap_or(json!(true));
            let enabled = thread_servers
                .and_then(|t| t.get(name))
                .cloned()
                .unwrap_or_else(|| settings_enabled.clone());
            json!({
                "name": name,
                "summary": transport_summary(&server["transport"]),
                "definedBy": defined_by,
                "settingsEnabled": settings_enabled,
                "enabled": enabled,
            })
        })
        .collect();
    mcp_servers.sort_by(by_name);
    let mut order: Vec<String> = Vec::new();
    let mut skills: HashMap<String, Map<String, Value>> = HashMap::new();
    for provider in providers {
        let workspace = provider["workspaceSnapshots"]
            .as_array()
            .and_then(|snapshots| {
                snapshots
                    .iter()
                    .find(|s| cwd.is_some() && s["cwd"].as_str() == cwd)
            });
        let list = workspace
            .and_then(|w| w["skills"].as_array())
            .or_else(|| provider["skills"].as_array());
        for skill in list.into_iter().flatten() {
            if skill["enabled"] != json!(true) {
                continue;
            }
            let Some(name) = skill["name"].as_str() else {
                continue;
            };
            let key = name.to_lowercase();
            let entry = skills.entry(key.clone()).or_insert_with(|| {
                order.push(key.clone());
                let mut entry = Map::new();
                entry.insert("name".into(), json!(name));
                if let Some(description) = skill.get("description").filter(|d| !d.is_null()) {
                    entry.insert("description".into(), description.clone());
                }
                entry.insert("providers".into(), json!([]));
                entry
            });
            let instance = provider["instanceId"].clone();
            if let Some(Value::Array(ids)) = entry.get_mut("providers")
                && !ids.contains(&instance)
            {
                ids.push(instance);
            }
        }
    }
    let mut skills: Vec<Value> = order
        .into_iter()
        .filter_map(|key| skills.remove(&key))
        .map(|mut entry| {
            let name = entry["name"].as_str().unwrap_or_default().to_owned();
            entry.insert(
                "settingsEnabled".into(),
                json!(!skill_disabled(&project_disabled, &name)),
            );
            entry.insert(
                "enabled".into(),
                json!(!skill_disabled(&effective_disabled, &name)),
            );
            Value::Object(entry)
        })
        .collect();
    skills.sort_by(by_name);
    json!({"mcpServers": mcp_servers, "skills": skills})
}

/// The `tools.list` handler.
pub async fn list(state: &SharedState, payload: &Value) -> Result<Value, Value> {
    let settings = state.host.settings.get();
    let mut project_id = payload
        .get("projectId")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let mut overrides = None;
    let mut cwd = None;
    if let Some(thread_id) = payload.get("threadId").and_then(Value::as_str) {
        let id = thread_id.to_owned();
        let row = state
            .read(move |connection| {
                use rusqlite::OptionalExtension;
                connection
                    .query_row(
                        "SELECT project_id, payload_json FROM orchestration_v2_projection_threads
                         WHERE thread_id = ?1",
                        [&id],
                        |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
                    )
                    .optional()
            })
            .await;
        let Ok(Some((project, payload_json))) = row else {
            return Err(json!({
                "_tag": "AgentToolsListError",
                "message": format!("Couldn't read thread {thread_id}."),
            }));
        };
        let thread: Value = serde_json::from_str(&payload_json).unwrap_or_default();
        overrides = thread.get("toolOverrides").cloned();
        cwd = thread
            .get("worktreePath")
            .and_then(Value::as_str)
            .map(str::to_owned);
        project_id = Some(project);
    }
    if cwd.is_none()
        && let Some(id) = project_id.clone()
    {
        cwd = state
            .read(move |connection| {
                use rusqlite::OptionalExtension;
                connection
                    .query_row(
                        "SELECT workspace_root FROM projection_projects WHERE project_id = ?1",
                        [&id],
                        |row| row.get::<_, String>(0),
                    )
                    .optional()
            })
            .await
            .ok()
            .flatten();
    }
    let mut providers = crate::server_config::read_providers(&state.config.caches_dir(), &settings);
    let status = &state.orchestrator.providers.status;
    status.attach_workspaces(&mut providers);
    Ok(list_agent_tools(
        &settings,
        project_id.as_deref(),
        overrides.as_ref(),
        &providers,
        cwd.as_deref(),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn project_and_thread_switches_apply_by_name() {
        let settings = json!({
            "mcpServers": {"b": {"enabled": true, "transport": {"type": "http", "url": "https://b"}},
                           "a": {"enabled": true, "transport": {"type": "stdio", "command": "x", "args": ["y"]}}},
            "disabledSkills": ["Lint"],
            "projectSettingsOverrides": {"p": {"mcpServers": {"b": {"enabled": false}}, "disabledSkills": {"lint": false}}},
        });
        let providers = vec![json!({"instanceId": "codex", "skills": [
            {"name": "lint", "enabled": true}, {"name": "Deploy", "description": "d", "enabled": true}]})];
        let overrides = json!({"skills": {"deploy": false}, "mcpServers": {"a": false}});
        let list = list_agent_tools(
            settings.as_object().unwrap(),
            Some("p"),
            Some(&overrides),
            &providers,
            None,
        );
        assert_eq!(
            list["mcpServers"][0],
            json!({"name": "a", "summary": "x y", "definedBy": "settings", "settingsEnabled": true, "enabled": false})
        );
        assert_eq!(list["mcpServers"][1]["settingsEnabled"], json!(false));
        assert_eq!(
            list["skills"][0],
            json!({"name": "Deploy", "description": "d", "providers": ["codex"], "settingsEnabled": true, "enabled": false})
        );
        assert_eq!(list["skills"][1]["settingsEnabled"], json!(true));
    }
}
