//! `resolveAgentTools` and `ProviderSessionManager.withEnvironmentReferences`: the user's MCP
//! servers and skill switches a thread's agent sessions get, project and thread overrides
//! applied, secrets materialized and `${NAME}` references expanded from the server's environment
//! or, for names it lacks, the user's login shell.

use serde_json::{Map, Value, json};

use super::tools_list::{merge_disabled_skills, merge_mcp_servers};
use crate::mcp::sessions::McpTools;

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

/// `isT3McpServer`: T3 itself gives agents a server of this name, on the environment or in a
/// project.
fn is_t3_mcp_server(settings: &Map<String, Value>, name: &str) -> bool {
    settings
        .get("mcpServers")
        .and_then(Value::as_object)
        .is_some_and(|servers| servers.contains_key(name))
        || settings
            .get("projectSettingsOverrides")
            .and_then(Value::as_object)
            .into_iter()
            .flat_map(|projects| projects.values())
            .any(|project| {
                project
                    .get("mcpServers")
                    .and_then(|servers| servers.get(name))
                    .and_then(|server| server.get("transport"))
                    .is_some_and(|transport| !transport.is_null())
            })
}

fn sorted_unique(mut names: Vec<String>) -> Vec<String> {
    names.sort();
    names.dedup();
    names
}

/// `resolveAgentTools` from secret-materialized settings: project overrides, then the thread's
/// own, disabled servers dropped. References are still unexpanded.
pub fn resolve(
    settings: &Map<String, Value>,
    project_id: Option<&str>,
    overrides: Option<&Value>,
) -> McpTools {
    let empty = Map::new();
    let environment = settings
        .get("mcpServers")
        .and_then(Value::as_object)
        .unwrap_or(&empty);
    let project = project_id.and_then(|id| settings.get("projectSettingsOverrides")?.get(id));
    let servers = merge_mcp_servers(
        environment,
        project
            .and_then(|p| p.get("mcpServers"))
            .and_then(Value::as_object),
    );
    let skills = merge_disabled_skills(
        &string_list(settings.get("disabledSkills")),
        project
            .and_then(|p| p.get("disabledSkills"))
            .and_then(Value::as_object),
    );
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
    let skills = merge_disabled_skills(&skills, thread_skills.as_ref());
    let mut enabled: Vec<Value> = servers
        .into_iter()
        .filter(|(name, server)| {
            thread_servers
                .and_then(|t| t.get(name))
                .or_else(|| server.get("enabled"))
                .and_then(Value::as_bool)
                .unwrap_or(true)
        })
        .map(|(name, server)| json!({"name": name, "transport": server["transport"]}))
        .collect();
    enabled.sort_by(|a, b| {
        crate::workspace::entries::locale_compare(
            a["name"].as_str().unwrap_or_default(),
            b["name"].as_str().unwrap_or_default(),
        )
    });
    // A server T3 itself gives the agent has its own switch; the list only reaches the agent's own.
    let agent_off = string_list(settings.get("disabledAgentMcpServers"))
        .into_iter()
        .filter(|name| !is_t3_mcp_server(settings, name))
        .collect();
    McpTools {
        servers: enabled,
        disabled_skills: sorted_unique(skills),
        disabled_agent_mcp_servers: sorted_unique(agent_off),
    }
}

/// `withEnvironmentReferences`: each `${NAME}` replaced from this process's environment or, for
/// names it lacks, the login shell (read each time, so a rotated token reaches the next session).
/// A server naming a variable that isn't set, with no default, is left out.
pub async fn with_environment_references(thread_id: &str, mut tools: McpTools) -> McpTools {
    let mut names: Vec<String> = Vec::new();
    for server in &tools.servers {
        for name in super::mcp_gateway::reference_names(&server["transport"]) {
            if !names.contains(&name) {
                names.push(name);
            }
        }
    }
    if names.is_empty() {
        return tools;
    }
    let unset: Vec<String> = names
        .iter()
        .filter(|name| std::env::var_os(name).is_none())
        .cloned()
        .collect();
    let shell = super::login_shell::read_variables(&unset).await;
    let lookup = |name: &str| {
        std::env::var(name)
            .ok()
            .or_else(|| shell.get(name).cloned())
    };
    let mut missing: Vec<String> = Vec::new();
    tools.servers = tools
        .servers
        .into_iter()
        .filter_map(|server| {
            let name = server["name"].as_str().unwrap_or_default().to_owned();
            match super::mcp_gateway::expand_references(&server["transport"], &lookup) {
                Ok(transport) => Some(json!({"name": name, "transport": transport})),
                Err(unset) => {
                    missing.extend(
                        unset
                            .into_iter()
                            .map(|variable| format!("{name} {variable}")),
                    );
                    None
                }
            }
        })
        .collect();
    if !missing.is_empty() {
        eprintln!(
            "Left out MCP servers whose environment variables aren't set. thread={thread_id} missing={missing:?}"
        );
    }
    tools
}

/// `mcpServerVariableRecord`: variables as a provider needs them; a redacted value that never
/// materialized is dropped.
pub fn variable_record(variables: &Value) -> Map<String, Value> {
    let mut record = Map::new();
    for variable in variables.as_array().into_iter().flatten() {
        let value = variable["value"].as_str().unwrap_or_default();
        if variable["valueRedacted"] == true && value.is_empty() {
            continue;
        }
        record.insert(
            variable["name"].as_str().unwrap_or_default().to_owned(),
            json!(value),
        );
    }
    record
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn project_and_thread_switches_decide_what_agents_get() {
        let settings = json!({
            "mcpServers": {
                "b": {"enabled": true, "transport": {"type": "http", "url": "https://b", "headers": []}},
                "a": {"enabled": false, "transport": {"type": "stdio", "command": "a", "args": [], "env": []}},
                "c": {"enabled": true, "transport": {"type": "http", "url": "https://c", "headers": []}},
            },
            "projectSettingsOverrides": {"p": {
                "mcpServers": {"a": {"enabled": true}, "d": {"enabled": true,
                    "transport": {"type": "http", "url": "https://d", "headers": []}}},
                "disabledSkills": {"Lint": true},
            }},
            "disabledSkills": ["fmt"],
            "disabledAgentMcpServers": ["own", "b", "d"],
        });
        let settings = settings.as_object().unwrap();
        let overrides = json!({"mcpServers": {"c": false}, "skills": {"fmt": true}});
        let tools = resolve(settings, Some("p"), Some(&overrides));
        let names: Vec<_> = tools.servers.iter().map(|s| s["name"].clone()).collect();
        assert_eq!(names, [json!("a"), json!("b"), json!("d")]);
        assert_eq!(tools.disabled_skills, ["Lint"]);
        assert_eq!(tools.disabled_agent_mcp_servers, ["own"]);
        let plain = resolve(settings, None, None);
        let names: Vec<_> = plain.servers.iter().map(|s| s["name"].clone()).collect();
        assert_eq!(names, [json!("b"), json!("c")]);
    }
}
