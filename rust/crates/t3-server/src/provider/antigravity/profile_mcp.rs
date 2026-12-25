//! The MCP servers a profile's own config loads. agy registers their tools while a session is
//! already open, so its first prompt waits for them.

use std::collections::HashSet;
use std::fs;
use std::path::Path;
use std::sync::LazyLock;
use std::time::Duration;

use regex::Regex;
use serde_json::Value;

fn read(path: &Path) -> Option<Value> {
    serde_json::from_str(&fs::read_to_string(path).ok()?).ok()
}

fn flag(value: &Value) -> Option<Option<bool>> {
    match value {
        Value::Null => Some(None),
        Value::Bool(flag) => Some(Some(*flag)),
        _ => None,
    }
}

fn enabled_names(file: &Path) -> Vec<String> {
    let names = || {
        let config = read(file)?;
        let servers = config["mcpServers"].as_object()?;
        let mut names = Vec::new();
        for (name, server) in servers {
            if !server.is_object() {
                return None;
            }
            if flag(&server["disabled"])? != Some(true) {
                names.push(name.clone());
            }
        }
        Some(names)
    };
    names().unwrap_or_default()
}

/// agy skips a plugin without a readable manifest, or one its manifest disables unless
/// `config.json` enables it.
fn is_loaded(plugin: &Path, enabled: Option<bool>) -> bool {
    if enabled == Some(false) {
        return false;
    }
    for segments in super::skills::PLUGIN_MANIFESTS {
        let path = segments
            .iter()
            .fold(plugin.to_owned(), |path, part| path.join(part));
        let Ok(text) = fs::read_to_string(path) else {
            continue;
        };
        let text = text.strip_prefix('\u{feff}').unwrap_or(&text);
        let manifest = serde_json::from_str::<Value>(text).ok();
        return manifest
            .filter(Value::is_object)
            .and_then(|manifest| flag(&manifest["disabled"]))
            .is_some_and(|disabled| disabled != Some(true) || enabled == Some(true));
    }
    false
}

/// `readAntigravityProfileMcpNames`.
pub(super) fn names(profile: &Path) -> Vec<String> {
    let config = profile.join("config");
    let mut names = enabled_names(&config.join("mcp_config.json"));
    let folder = config.join("plugins");
    let mut plugins: Vec<String> = fs::read_dir(&folder)
        .into_iter()
        .flatten()
        .flatten()
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .collect();
    if plugins.is_empty() {
        return names;
    }
    plugins.sort();
    let preferences = read(&config.join("config.json")).unwrap_or(Value::Null);
    for plugin in plugins {
        let own = folder.join(&plugin);
        let enabled = preferences["plugins"][&plugin]["enabled"].as_bool();
        if is_loaded(&own, enabled) {
            // agy reports a plugin's server under both names.
            let servers = enabled_names(&own.join("mcp_config.json"));
            names.extend(servers.iter().map(|name| format!("{plugin}_{name}")));
        }
    }
    names
}

/// `waitForAntigravityProfileMcpServers`: the language server in this process knows which servers
/// have settled.
pub(crate) async fn wait(profile: &Path, log_file: &Path) {
    static PORT: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(
            r"(?m)^I.* server\.go:\d+\] Language server listening on random port at (\d+) for HTTP\r?$",
        )
        .expect("regex")
    });
    let names = names(profile);
    if names.is_empty() {
        return;
    }
    let Ok(log) = fs::read(log_file) else {
        return;
    };
    let log = String::from_utf8_lossy(&log);
    let port = PORT
        .captures(&log)
        .and_then(|port| port[1].parse::<u16>().ok());
    let Some(port) = port.filter(|port| *port > 0) else {
        return;
    };
    let client = crate::http_client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .build();
    let Ok(client) = client else {
        return;
    };
    let url = format!(
        "http://127.0.0.1:{port}/exa.language_server_pb.LanguageServerService/GetMcpServerStates"
    );
    let are_settled = async || {
        let request = client
            .post(&url)
            .header("Connect-Protocol-Version", "1")
            .header("Content-Type", "application/json")
            .body("{}");
        let answer = request.send().await.ok()?.error_for_status().ok()?;
        let answer: Value = answer.json().await.ok()?;
        let mut settled = HashSet::new();
        for state in answer
            .get("states")
            .map_or(Some(&Vec::new()), Value::as_array)?
        {
            let (name, status) = (
                state["spec"]["serverName"].as_str()?,
                state["status"].as_str()?,
            );
            if matches!(
                status,
                "MCP_SERVER_STATUS_READY"
                    | "MCP_SERVER_STATUS_ERROR"
                    | "MCP_SERVER_STATUS_DISABLED_BY_ADMIN"
            ) {
                settled.insert(name.to_owned());
            }
        }
        Some(names.iter().all(|name| settled.contains(name)))
    };
    let _ = tokio::time::timeout(Duration::from_secs(10), async {
        // A server that does not answer holds nothing up.
        while are_settled().await == Some(false) {
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
    })
    .await;
}
