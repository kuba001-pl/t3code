//! `tools.agentMcpServers` (`apps/server/src/mcp/AgentMcpServers.ts`): the MCP servers agents load
//! from their own config files, offered for T3's list. Read-only.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use regex::Regex;
use serde_json::{Map, Value, json};

/// Only a plain reference, alone or after an auth scheme: a fallback or other text beside it can
/// hold the secret itself.
static REFERENCE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^(?:(?:Bearer|Basic|Token) )?\$\{(?:env:)?[A-Za-z_][A-Za-z0-9_]*\}$")
        .expect("reference pattern")
});

struct Found {
    name: String,
    transport: Option<Value>,
    unsupported: Option<&'static str>,
    values_to_enter: Vec<String>,
    dropped: Vec<String>,
    disabled: bool,
    project: Option<String>,
}

fn variables(record: Option<&Value>, to_enter: &mut Vec<String>, suffix: &str) -> Vec<Value> {
    let Some(Value::Object(record)) = record else {
        return Vec::new();
    };
    record
        .iter()
        .filter_map(|(name, value)| {
            let value = value.as_str()?;
            if REFERENCE.is_match(value) {
                return Some(json!({"name": name, "value": value, "sensitive": false}));
            }
            to_enter.push(format!("{name}{suffix}"));
            Some(json!({"name": name, "value": "", "sensitive": true}))
        })
        .collect()
}

/// `decodeTransport`: the shape `McpServerTransport` accepts (trimmed non-empty command or URL).
fn valid_transport(transport: &Value) -> bool {
    let non_empty = |key: &str| {
        transport[key]
            .as_str()
            .is_some_and(|v| !v.trim().is_empty())
    };
    let names_ok = |key: &str| {
        transport[key].as_array().is_some_and(|vars| {
            vars.iter()
                .all(|v| v["name"].as_str().is_some_and(|n| !n.trim().is_empty()))
        })
    };
    match transport["type"].as_str() {
        Some("stdio") => non_empty("command") && names_ok("env"),
        Some("http") => non_empty("url") && names_ok("headers"),
        _ => false,
    }
}

/// The decoded transport: trimmed command or URL, variables with their decoding defaults.
fn trimmed_transport(mut transport: Value) -> Value {
    for key in ["command", "url"] {
        if let Some(value) = transport[key].as_str().map(|v| v.trim().to_owned()) {
            transport[key] = json!(value);
        }
    }
    for key in ["env", "headers"] {
        if let Some(Value::Array(vars)) = transport.get_mut(key) {
            for var in vars.iter_mut() {
                *var = json!({
                    "name": var["name"].as_str().unwrap_or_default().trim(),
                    "value": var["value"].as_str().unwrap_or_default(),
                    "sensitive": var["sensitive"].as_bool().unwrap_or(false),
                });
            }
        }
    }
    transport
}

#[allow(clippy::too_many_arguments)]
fn found(
    name: &str,
    transport: Option<Value>,
    unsupported: Option<&'static str>,
    values_to_enter: Vec<String>,
    dropped: Vec<String>,
    disabled: bool,
    project: Option<&str>,
) -> Option<Found> {
    let transport = match unsupported {
        Some(_) => None,
        None => {
            let transport = transport?;
            if !valid_transport(&transport) {
                return None;
            }
            Some(trimmed_transport(transport))
        }
    };
    Some(Found {
        name: name.to_owned(),
        transport,
        unsupported,
        values_to_enter,
        dropped,
        disabled,
        project: project.map(str::to_owned),
    })
}

const JSON_ENTRY_KEYS: &[&str] = &[
    "type",
    "command",
    "args",
    "env",
    "url",
    "serverUrl",
    "httpUrl",
    "headers",
    "disabled",
    "enabled",
];

fn string_args(entry: &Map<String, Value>) -> Vec<Value> {
    entry
        .get("args")
        .and_then(Value::as_array)
        .map(|args| args.iter().filter(|a| a.is_string()).cloned().collect())
        .unwrap_or_default()
}

fn json_entry(name: &str, entry: &Value, project: Option<&str>) -> Option<Found> {
    let entry = entry.as_object()?;
    let mut to_enter = Vec::new();
    let dropped: Vec<String> = entry
        .keys()
        .filter(|k| !JSON_ENTRY_KEYS.contains(&k.as_str()))
        .cloned()
        .collect();
    let disabled =
        entry.get("disabled") == Some(&json!(true)) || entry.get("enabled") == Some(&json!(false));
    if let Some(command) = entry.get("command").and_then(Value::as_str) {
        let env = variables(entry.get("env"), &mut to_enter, "");
        let transport =
            json!({"type": "stdio", "command": command, "args": string_args(entry), "env": env});
        return found(
            name,
            Some(transport),
            None,
            to_enter,
            dropped,
            disabled,
            project,
        );
    }
    let url = ["url", "serverUrl", "httpUrl"]
        .iter()
        .find_map(|k| entry.get(*k).and_then(Value::as_str))?;
    if entry.get("type") == Some(&json!("sse")) {
        return found(
            name,
            None,
            Some("sse"),
            to_enter,
            dropped,
            disabled,
            project,
        );
    }
    let headers = variables(entry.get("headers"), &mut to_enter, " header");
    let transport = json!({"type": "http", "url": url, "headers": headers});
    found(
        name,
        Some(transport),
        None,
        to_enter,
        dropped,
        disabled,
        project,
    )
}

fn json_servers(servers: Option<&Value>, project: Option<&str>) -> Vec<Found> {
    let Some(Value::Object(servers)) = servers else {
        return Vec::new();
    };
    servers
        .iter()
        .filter_map(|(name, entry)| json_entry(name, entry, project))
        .collect()
}

/// `jsonc-parser`'s lenient parse: comments and trailing commas allowed.
fn parse_jsonc(text: &str) -> Option<Value> {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    let mut in_string = false;
    while let Some(c) = chars.next() {
        if in_string {
            out.push(c);
            if c == '\\' {
                if let Some(next) = chars.next() {
                    out.push(next);
                }
            } else if c == '"' {
                in_string = false;
            }
            continue;
        }
        match c {
            '"' => {
                in_string = true;
                out.push(c);
            }
            '/' if chars.peek() == Some(&'/') => {
                for next in chars.by_ref() {
                    if next == '\n' {
                        out.push('\n');
                        break;
                    }
                }
            }
            '/' if chars.peek() == Some(&'*') => {
                chars.next();
                let mut last = ' ';
                for next in chars.by_ref() {
                    if last == '*' && next == '/' {
                        break;
                    }
                    last = next;
                }
            }
            _ => out.push(c),
        }
    }
    static TRAILING: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r",(\s*[}\]])").expect("trailing comma pattern"));
    serde_json::from_str(&TRAILING.replace_all(&out, "$1")).ok()
}

fn parse_mcp_servers_json(text: &str) -> Vec<Found> {
    parse_jsonc(text)
        .map(|file| json_servers(file.get("mcpServers"), None))
        .unwrap_or_default()
}

fn parse_claude_json(text: &str) -> Vec<Found> {
    let Some(file) = parse_jsonc(text) else {
        return Vec::new();
    };
    let mut servers = json_servers(file.get("mcpServers"), None);
    if let Some(Value::Object(projects)) = file.get("projects") {
        for (folder, project) in projects {
            servers.extend(json_servers(project.get("mcpServers"), Some(folder)));
        }
    }
    servers
}

const CODEX_ENTRY_KEYS: &[&str] = &[
    "command",
    "args",
    "env",
    "env_vars",
    "url",
    "bearer_token_env_var",
    "http_headers",
    "env_http_headers",
    "enabled",
];

fn first_by_name(entries: Vec<Value>, fold: bool) -> Vec<Value> {
    let mut seen = HashSet::new();
    entries
        .into_iter()
        .filter(|entry| {
            let name = entry["name"].as_str().unwrap_or_default();
            seen.insert(if fold {
                name.to_lowercase()
            } else {
                name.to_owned()
            })
        })
        .collect()
}

fn parse_codex_toml(text: &str) -> Vec<Found> {
    let Ok(file) = text.parse::<toml::Table>() else {
        return Vec::new();
    };
    let Ok(file) = serde_json::to_value(file) else {
        return Vec::new();
    };
    let Some(Value::Object(servers)) = file.get("mcp_servers") else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for (name, entry) in servers {
        let Some(entry) = entry.as_object() else {
            continue;
        };
        let mut to_enter = Vec::new();
        let dropped: Vec<String> = entry
            .keys()
            .filter(|k| !CODEX_ENTRY_KEYS.contains(&k.as_str()))
            .cloned()
            .collect();
        let disabled = entry.get("enabled") == Some(&json!(false));
        let passed_through: Vec<Value> = entry
            .get("env_vars")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .map(|var| json!({"name": var, "value": format!("${{{var}:-}}")}))
            .collect();
        if let Some(command) = entry.get("command").and_then(Value::as_str) {
            let mut env = variables(entry.get("env"), &mut to_enter, "");
            env.extend(passed_through);
            let env = first_by_name(env, false);
            let transport = json!({"type": "stdio", "command": command, "args": string_args(entry), "env": env});
            out.extend(found(
                name,
                Some(transport),
                None,
                to_enter,
                dropped,
                disabled,
                None,
            ));
            continue;
        }
        let Some(url) = entry.get("url").and_then(Value::as_str) else {
            continue;
        };
        let mut headers = variables(entry.get("http_headers"), &mut to_enter, " header");
        if let Some(bearer) = entry.get("bearer_token_env_var").and_then(Value::as_str) {
            headers
                .push(json!({"name": "Authorization", "value": format!("Bearer ${{{bearer}}}")}));
        }
        if let Some(Value::Object(env_headers)) = entry.get("env_http_headers") {
            for (header, var) in env_headers {
                if let Some(var) = var.as_str() {
                    headers.push(json!({"name": header, "value": format!("${{{var}:-}}")}));
                }
            }
        }
        let transport =
            json!({"type": "http", "url": url, "headers": first_by_name(headers, true)});
        out.extend(found(
            name,
            Some(transport),
            None,
            to_enter,
            dropped,
            disabled,
            None,
        ));
    }
    out
}

struct ConfigFile {
    agent: &'static str,
    driver: &'static str,
    path: PathBuf,
    parse: fn(&str) -> Vec<Found>,
}

fn config_files(home: &Path) -> Vec<ConfigFile> {
    let dir = |variable: &str, fallback: &str| {
        std::env::var(variable)
            .ok()
            .map(|v| v.trim().to_owned())
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| home.join(fallback))
    };
    vec![
        ConfigFile {
            agent: "Claude",
            driver: "claudeAgent",
            path: dir("CLAUDE_CONFIG_DIR", "").join(".claude.json"),
            parse: parse_claude_json,
        },
        ConfigFile {
            agent: "Codex",
            driver: "codex",
            path: dir("CODEX_HOME", ".codex").join("config.toml"),
            parse: parse_codex_toml,
        },
        ConfigFile {
            agent: "Grok Build",
            driver: "cursor",
            path: dir("CURSOR_CONFIG_DIR", ".cursor").join("mcp.json"),
            parse: parse_mcp_servers_json,
        },
        ConfigFile {
            agent: "Kiro",
            driver: "kiro",
            path: home.join(".kiro/settings/mcp.json"),
            parse: parse_mcp_servers_json,
        },
        ConfigFile {
            agent: "Antigravity",
            driver: "antigravity",
            path: home.join(".gemini/antigravity/mcp_config.json"),
            parse: parse_mcp_servers_json,
        },
        ConfigFile {
            agent: "fx",
            driver: "fx",
            path: dir("FX_HOME", ".fx").join("mcp.json"),
            parse: parse_mcp_servers_json,
        },
    ]
}

/// `sameServerKey`: two files name the same server when everything T3 would save matches.
fn same_server_key(server: &Found) -> String {
    let Some(transport) = &server.transport else {
        return format!(
            "{}\n{}",
            server.name,
            server.unsupported.unwrap_or_default()
        );
    };
    let exact = |text: &str| format!("{}:{text}", text.encode_utf16().count());
    let stdio = transport["type"] == "stdio";
    let mut parts = vec![
        server.name.clone(),
        transport["type"].as_str().unwrap_or_default().to_owned(),
    ];
    if stdio {
        parts.push(transport["command"].as_str().unwrap_or_default().to_owned());
        parts.extend(
            transport["args"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .map(str::to_owned),
        );
    } else {
        parts.push(transport["url"].as_str().unwrap_or_default().to_owned());
    }
    let values = if stdio {
        &transport["env"]
    } else {
        &transport["headers"]
    };
    for value in values.as_array().into_iter().flatten() {
        parts.push(value["name"].as_str().unwrap_or_default().to_owned());
        parts.push(value["value"].as_str().unwrap_or_default().to_owned());
    }
    parts.iter().map(|p| exact(p)).collect()
}

/// `AgentMcpServers.list`.
pub fn list() -> Value {
    let home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_default();
    let home_text = home.display().to_string();
    let tilde = |file: &str| {
        if file == home_text || file.starts_with(&format!("{home_text}/")) {
            format!("~{}", &file[home_text.len()..])
        } else {
            file.to_owned()
        }
    };
    let mut merged: Vec<(String, Map<String, Value>)> = Vec::new();
    for config in config_files(&home) {
        let Ok(text) = std::fs::read_to_string(&config.path) else {
            continue;
        };
        for server in (config.parse)(&text) {
            let mut source = Map::new();
            source.insert("agent".into(), json!(config.agent));
            source.insert("driver".into(), json!(config.driver));
            source.insert(
                "file".into(),
                json!(tilde(&config.path.display().to_string())),
            );
            if let Some(project) = &server.project {
                source.insert("project".into(), json!(tilde(project)));
            }
            if server.disabled {
                source.insert("disabled".into(), json!(true));
            }
            let key = same_server_key(&server);
            if let Some((_, existing)) = merged.iter_mut().find(|(k, _)| *k == key) {
                if let Some(Value::Array(sources)) = existing.get_mut("sources") {
                    sources.push(Value::Object(source));
                }
                if let Some(Value::Array(dropped)) = existing.get_mut("dropped") {
                    for setting in &server.dropped {
                        if !dropped.iter().any(|d| d == setting) {
                            dropped.push(json!(setting));
                        }
                    }
                }
                continue;
            }
            let mut entry = Map::new();
            entry.insert("name".into(), json!(server.name));
            if let Some(transport) = server.transport {
                entry.insert("transport".into(), transport);
            }
            if let Some(unsupported) = server.unsupported {
                entry.insert("unsupported".into(), json!(unsupported));
            }
            entry.insert("valuesToEnter".into(), json!(server.values_to_enter));
            entry.insert("dropped".into(), json!(server.dropped));
            entry.insert("sources".into(), json!([Value::Object(source)]));
            merged.push((key, entry));
        }
    }
    json!({"servers": merged.into_iter().map(|(_, e)| Value::Object(e)).collect::<Vec<_>>()})
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn written_values_stay_behind_and_references_come_along() {
        let servers = parse_mcp_servers_json(
            r#"{ // comment
              "mcpServers": {"a": {"command": "x", "env": {"K": "secret", "R": "${R}"}, "foo": 1,},}}"#,
        );
        assert_eq!(servers.len(), 1);
        assert_eq!(servers[0].values_to_enter, ["K"]);
        assert_eq!(servers[0].dropped, ["foo"]);
        assert_eq!(
            servers[0].transport.as_ref().unwrap()["env"],
            json!([{"name": "K", "value": "", "sensitive": true}, {"name": "R", "value": "${R}", "sensitive": false}])
        );
    }

    #[test]
    fn codex_tables_pass_variables_through() {
        let servers = parse_codex_toml(
            "[mcp_servers.z]\nurl = \"https://x\"\nbearer_token_env_var = \"TOK\"\n[mcp_servers.a]\ncommand = \"c\"\nenv_vars = [\"HOME\"]\n",
        );
        assert_eq!(
            servers.iter().map(|s| s.name.as_str()).collect::<Vec<_>>(),
            ["z", "a"]
        );
        assert_eq!(
            servers[0].transport.as_ref().unwrap()["headers"],
            json!([{"name": "Authorization", "value": "Bearer ${TOK}", "sensitive": false}])
        );
        assert_eq!(
            servers[1].transport.as_ref().unwrap()["env"],
            json!([{"name": "HOME", "value": "${HOME:-}", "sensitive": false}])
        );
    }
}
