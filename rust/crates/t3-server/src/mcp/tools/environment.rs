//! The environment toolkit (`toolkits/environment/handlers.ts`): `t3_environment_read`,
//! `t3_environment_preferences_update`, `t3_mcp_servers_read`, `t3_mcp_server_update`; and the
//! link tools (`toolkits/orchestrator/handlers.ts`): `t3_environment_links`,
//! `t3_environment_link`, `t3_environment_unlink`. This server links no environments, so the
//! link tools answer as one with none stored.

use serde_json::{Map, Value, json};
use unicode_segmentation::UnicodeSegmentation;

use super::access;
use super::writes;
use super::{failure, ok};
use crate::SharedState;
use crate::mcp::{Caller, ToolResult};
use crate::orchestration::str_field;

const INSTRUCTIONS_LIMIT: usize = 4000;
const NOT_LISTED: &str =
    "Not listed: not linked yet. Call t3_environment_link with a hint from the user's words.";

fn invalid(message: &str) -> Value {
    failure("invalid_request", message)
}

fn is_mark(c: char) -> bool {
    use icu_properties::CodePointMapData;
    use icu_properties::props::GeneralCategory;
    matches!(
        CodePointMapData::<GeneralCategory>::new().get(c),
        GeneralCategory::NonspacingMark
            | GeneralCategory::SpacingMark
            | GeneralCategory::EnclosingMark
    )
}

/// `cutInstructions`: whole grapheme clusters within `limit` code points.
fn cut_instructions(text: &str, limit: usize) -> (String, bool) {
    let mut starts: Vec<usize> = Vec::new();
    let mut count = 0;
    for (index, segment) in text.grapheme_indices(true) {
        count += segment.chars().count();
        if count > limit {
            let mut end = index;
            while end > 0 && text[end..].chars().next().is_some_and(is_mark) {
                end = starts.pop().unwrap_or(0);
            }
            return (text[..end].to_owned(), true);
        }
        starts.push(index);
    }
    (text.to_owned(), false)
}

/// `preferences`.
fn preferences(settings: &Map<String, Value>) -> Value {
    let mut out = Map::new();
    if let Some(mode) = settings
        .get("defaultThreadEnvMode")
        .filter(|m| !m.is_null())
    {
        out.insert("defaultThreadEnvMode".into(), mode.clone());
    }
    for key in ["newWorktreesStartFromOrigin", "enableProviderUpdateChecks"] {
        if let Some(value) = settings.get(key) {
            out.insert(key.into(), value.clone());
        }
    }
    out.insert(
        "backgroundActivity".into(),
        json!({"profile": settings.get("backgroundActivity").map_or(Value::Null, |a| a["profile"].clone())}),
    );
    // Decoded settings hold `customInstructions`, a transformed field, after the plain ones.
    let mut style = settings
        .get("sourceControlWritingStyle")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let instructions = style
        .shift_remove("customInstructions")
        .unwrap_or_else(|| json!(""));
    let (text, truncated) = cut_instructions(
        instructions.as_str().unwrap_or_default(),
        INSTRUCTIONS_LIMIT,
    );
    style.insert("customInstructions".into(), json!(text));
    style.insert("truncated".into(), json!(truncated));
    out.insert("sourceControlWritingStyle".into(), Value::Object(style));
    Value::Object(out)
}

/// A JS number: whole values without a fraction.
fn number(value: f64) -> Value {
    if value.fract() == 0.0 && value.abs() < 9.0e15 {
        json!(value as i64)
    } else {
        json!(value)
    }
}

fn gigabytes(bytes: f64) -> Value {
    number((bytes / 1e9 * 10.0).round() / 10.0)
}

/// `psiAverage`: `<kind> ... <window>=<n>` from a PSI file.
fn psi_average(text: &str, kind: &str, window: &str) -> Option<f64> {
    let line = text
        .lines()
        .find(|line| line.starts_with(&format!("{kind} ")))?;
    line.split_whitespace()
        .find_map(|field| field.strip_prefix(&format!("{window}=")))
        .and_then(|value| value.parse().ok())
}

/// `grade` from a calm previous level.
fn grade(value: Option<f64>, elevated: f64, severe: f64) -> &'static str {
    match value {
        Some(value) if value >= severe => "severe",
        Some(value) if value >= elevated => "elevated",
        _ => "none",
    }
}

fn worst(levels: &[&'static str]) -> &'static str {
    let rank = |level: &str| match level {
        "severe" => 2,
        "elevated" => 1,
        _ => 0,
    };
    levels
        .iter()
        .copied()
        .max_by_key(|level| rank(level))
        .unwrap_or("none")
}

/// `HostResources.readPressure`: one sample graded from calm (`nextPressureLevels`).
fn pressure(snapshot: &Value) -> Value {
    let read = |path: &str| std::fs::read_to_string(path).unwrap_or_default();
    let memory_psi = read("/proc/pressure/memory");
    let cpu_psi = read("/proc/pressure/cpu");
    let io_psi = read("/proc/pressure/io");
    let memory_some = psi_average(&memory_psi, "some", "avg10");
    let memory_full = psi_average(&memory_psi, "full", "avg10");
    let memory = if memory_some.is_some() || memory_full.is_some() {
        worst(&[
            grade(memory_some, 10.0, f64::INFINITY),
            grade(memory_full, 2.0, 10.0),
        ])
    } else {
        "none"
    };
    let cpu = grade(psi_average(&cpu_psi, "some", "avg60"), 25.0, 60.0);
    let io = grade(psi_average(&io_psi, "full", "avg60"), 10.0, 30.0);
    const GIB: f64 = 1024.0 * 1024.0 * 1024.0;
    let disk = match (
        snapshot["diskFreeBytes"].as_f64(),
        snapshot["diskTotalBytes"].as_f64(),
    ) {
        (Some(free), Some(total)) if free < (5.0 * GIB).min(total * 0.05) => "severe",
        (Some(free), Some(total)) if free < (20.0 * GIB).min(total * 0.15) => "elevated",
        _ => "none",
    };
    json!({"memory": memory, "cpu": cpu, "io": io, "disk": disk})
}

async fn machine(state: &SharedState) -> Value {
    let base = &state.config.base_dir;
    let snapshot = crate::host::host_resources::read_snapshot(base, &base.join("worktrees")).await;
    let pressure = pressure(&snapshot);
    json!({
        "pressure": pressure,
        "cpuCount": snapshot["cpuCount"],
        "cpuUsedPercent": snapshot["cpuUtilization"]
            .as_f64()
            .map_or(Value::Null, |used| number((used * 100.0).round())),
        "memoryAvailableGb": gigabytes(snapshot["availableMemoryBytes"].as_f64().unwrap_or_default()),
        "memoryTotalGb": gigabytes(snapshot["totalMemoryBytes"].as_f64().unwrap_or_default()),
        "diskFreeGb": snapshot["diskFreeBytes"].as_f64().map_or(Value::Null, gigabytes),
    })
}

/// The toolkit's `access`: a caller that may control threads, of this environment.
async fn environment_access(state: &SharedState, caller: &Caller) -> Result<(), Value> {
    access::read_caller(state, caller).await.map(|_| ())
}

pub async fn read(state: &SharedState, caller: &Caller) -> ToolResult {
    environment_access(state, caller).await?;
    let settings = state.host.settings.get();
    let descriptor = &state.descriptor;
    ok(json!({
        "environmentId": descriptor["environmentId"],
        "label": descriptor["label"],
        "serverVersion": descriptor["serverVersion"],
        "platform": descriptor["platform"],
        "preferences": preferences(&settings),
        "machine": machine(state).await,
    }))
}

pub async fn update_preferences(state: &SharedState, caller: &Caller, args: &Value) -> ToolResult {
    writes::environment_writer(state, caller).await?;
    let lock = writes::caller_lock(state, caller);
    let _guard = match &lock {
        Some(lock) => Some(lock.lock().await),
        None => None,
    };
    writes::environment_writer(state, caller).await?;
    environment_access(state, caller).await?;
    let patch = args.as_object().cloned().unwrap_or_default();
    let saved = state
        .host
        .settings
        .update(&patch, None)
        .await
        .map_err(|_| access::unavailable())?;
    ok(preferences(&saved))
}

/// Whether a saved value is there: settings keep a sensitive one in the secret store and read
/// back only its redacted marker.
fn holds_value(variable: &Value) -> bool {
    variable["valueRedacted"] == true || variable["value"].as_str().is_some_and(|v| !v.is_empty())
}

/// A variable as the view shows it: a secret only as `{ stored }`.
fn variable_values(variables: &Value) -> Value {
    let mut out = Map::new();
    for variable in variables.as_array().into_iter().flatten() {
        let name = str_field(variable, "name").unwrap_or_default().to_owned();
        let value = if variable["sensitive"] == true {
            json!({"stored": holds_value(variable)})
        } else {
            variable["value"].clone()
        };
        out.insert(name, value);
    }
    Value::Object(out)
}

/// `mcpServersView`.
fn servers_view(servers: Option<&Value>) -> Value {
    let mut out = Map::new();
    for (name, entry) in servers.and_then(Value::as_object).into_iter().flatten() {
        let enabled = entry["enabled"].clone();
        let transport = &entry["transport"];
        let view = if transport.is_null() {
            json!({"enabled": enabled})
        } else if transport["type"] == "stdio" {
            json!({
                "enabled": enabled,
                "command": transport["command"],
                "args": transport["args"],
                "env": variable_values(&transport["env"]),
            })
        } else {
            let mut view = json!({
                "enabled": enabled,
                "url": transport["url"],
                "headers": variable_values(&transport["headers"]),
            });
            if let Some(oauth) = transport.get("oauth").filter(|o| !o.is_null()) {
                let mut shown = json!({"clientId": oauth["clientId"]});
                if let Some(secret) = oauth.get("clientSecret").filter(|s| !s.is_null()) {
                    shown["clientSecret"] = if secret["sensitive"] == true {
                        json!({"stored": holds_value(secret)})
                    } else {
                        secret["value"].clone()
                    };
                }
                view["oauth"] = shown;
            }
            view
        };
        out.insert(name.clone(), view);
    }
    json!({"servers": out})
}

async fn require_project(state: &SharedState, project_id: &str) -> Result<(), Value> {
    match super::project::project_row(state, project_id).await? {
        Some(_) => Ok(()),
        None => Err(invalid("The project was not found.")),
    }
}

fn project_servers<'a>(settings: &'a Map<String, Value>, project_id: &str) -> Option<&'a Value> {
    settings
        .get("projectSettingsOverrides")
        .and_then(|o| o.get(project_id))
        .and_then(|entry| entry.get("mcpServers"))
}

pub async fn read_servers(state: &SharedState, caller: &Caller, args: &Value) -> ToolResult {
    environment_access(state, caller).await?;
    let settings = state.host.settings.get();
    match str_field(args, "projectId") {
        None => ok(servers_view(settings.get("mcpServers"))),
        Some(project_id) => {
            require_project(state, project_id).await?;
            ok(servers_view(project_servers(&settings, project_id)))
        }
    }
}

/// `mcpServerConfig`: the saved form of a server a tool call describes.
fn server_config(
    secrets: &std::path::Path,
    server: &Value,
    existing: Option<&Value>,
    project_id: Option<&str>,
) -> Result<Value, Value> {
    let command = server.get("command").filter(|v| !v.is_null());
    let url = server.get("url").filter(|v| !v.is_null());
    let given = |key: &str| server.get(key).is_some_and(|v| !v.is_null());
    if command.is_none() == url.is_none() {
        return Err(invalid("Give either `command` or `url`."));
    }
    if command.is_some() && given("headers") {
        return Err(invalid("`headers` go with `url`."));
    }
    if url.is_some() && (given("args") || given("env")) {
        return Err(invalid("`args` and `env` go with `command`."));
    }
    if command.is_some() && given("oauth") {
        return Err(invalid("`oauth` goes with `url`."));
    }
    let entries = server
        .get(if command.is_none() { "headers" } else { "env" })
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let transport = existing.map(|e| &e["transport"]).filter(|t| !t.is_null());
    let same_transport = transport.is_some_and(|t| command.is_some() == (t["type"] == "stdio"));
    let stored: Vec<&str> = match transport {
        Some(t) if same_transport => t[if t["type"] == "stdio" {
            "env"
        } else {
            "headers"
        }]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|v| v["sensitive"] == true && holds_value(v))
        .filter_map(|v| str_field(v, "name"))
        .collect(),
        _ => Vec::new(),
    };
    for (name, value) in &entries {
        if value.is_string() {
            continue;
        }
        if value.get("stored").is_some() && !stored.contains(&name.as_str()) {
            return Err(invalid(&format!("No secret is stored for {name}.")));
        }
        if value.get("secretRef").is_some() && project_id.is_none() {
            return Err(invalid(
                "A `secretRef` can only be used from the thread that asked for it.",
            ));
        }
    }
    let oauth_secret = server
        .get("oauth")
        .and_then(|o| o.get("clientSecret"))
        .filter(|s| !s.is_null());
    let stored_oauth_secret = transport.is_some_and(|t| {
        t["type"] == "http"
            && t["oauth"]["clientSecret"]["sensitive"] == true
            && holds_value(&t["oauth"]["clientSecret"])
    });
    if let Some(secret) = oauth_secret.filter(|s| !s.is_string()) {
        if secret.get("stored").is_some() && !stored_oauth_secret {
            return Err(invalid("No OAuth client secret is stored for this server."));
        }
        if secret.get("secretRef").is_some() && project_id.is_none() {
            return Err(invalid(
                "A `secretRef` can only be used from the thread that asked for it.",
            ));
        }
    }
    let consume = |secret: &Value| -> Result<String, Value> {
        let secret_ref = secret["secretRef"].as_str().unwrap_or_default();
        super::secret::consume(secrets, secret_ref, project_id.unwrap_or_default())
            .map_err(|reason| invalid(super::secret::failure_message(reason)))
    };
    let mut variables = Vec::new();
    for (name, value) in &entries {
        variables.push(match value {
            Value::String(text) => json!({"name": name, "value": text, "sensitive": false}),
            _ if value.get("stored").is_some() => {
                json!({"name": name, "value": "", "sensitive": true, "valueRedacted": true})
            }
            _ => {
                let secret = consume(value)?;
                let prefix = value["prefix"].as_str().unwrap_or_default();
                json!({"name": name, "value": format!("{prefix}{secret}"), "sensitive": true})
            }
        });
    }
    let client_secret = match oauth_secret {
        None => None,
        Some(Value::String(text)) => Some(json!({"value": text, "sensitive": false})),
        Some(secret) if secret.get("stored").is_some() => {
            Some(json!({"value": "", "sensitive": true, "valueRedacted": true}))
        }
        Some(secret) => {
            let value = consume(secret)?;
            let prefix = secret["prefix"].as_str().unwrap_or_default();
            Some(json!({"value": format!("{prefix}{value}"), "sensitive": true}))
        }
    };
    let enabled = server
        .get("enabled")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let transport = match command {
        None => {
            let mut transport = json!({"type": "http", "url": url, "headers": variables});
            if let Some(oauth) = server.get("oauth").filter(|o| !o.is_null()) {
                let mut saved = json!({"clientId": oauth["clientId"]});
                if let Some(secret) = client_secret {
                    saved["clientSecret"] = secret;
                }
                transport["oauth"] = saved;
            }
            transport
        }
        Some(command) => json!({
            "type": "stdio",
            "command": command,
            "args": server.get("args").filter(|a| !a.is_null()).cloned().unwrap_or_else(|| json!([])),
            "env": variables,
        }),
    };
    Ok(json!({"enabled": enabled, "transport": transport}))
}

/// `projectServerEntry`: its own server, or with only `enabled`, a switch on the environment's.
fn project_server_entry(
    secrets: &std::path::Path,
    server: &Value,
    existing: Option<&Value>,
    inherited: Option<&Value>,
    project_id: Option<&str>,
) -> Result<Value, Value> {
    let given = |key: &str| server.get(key).is_some_and(|v| !v.is_null());
    if given("command") || given("url") {
        return server_config(secrets, server, existing, project_id);
    }
    if given("args") || given("env") || given("headers") {
        return Err(invalid(
            "Give `command` or `url`, or only `enabled` to switch the environment's.",
        ));
    }
    if inherited.is_none() {
        return Err(invalid(
            "The environment has no server by that name to switch.",
        ));
    }
    Ok(json!({"enabled": server.get("enabled").and_then(Value::as_bool).unwrap_or(true)}))
}

pub async fn update_server(state: &SharedState, caller: &Caller, args: &Value) -> ToolResult {
    writes::environment_writer(state, caller).await?;
    let lock = writes::caller_lock(state, caller);
    let _guard = match &lock {
        Some(lock) => Some(lock.lock().await),
        None => None,
    };
    let context = writes::environment_writer(state, caller).await?;
    environment_access(state, caller).await?;
    let caller_project = context
        .shell
        .as_ref()
        .and_then(|s| str_field(s, "projectId"))
        .map(str::to_owned);
    let name = str_field(args, "name").unwrap_or_default().to_owned();
    let server = args.get("server").filter(|s| !s.is_null());
    let current = state.host.settings.get();
    if let Some(project_id) = str_field(args, "projectId") {
        require_project(state, project_id).await?;
        let servers = project_servers(&current, project_id);
        let entry = match server {
            None => None,
            Some(server) => Some(project_server_entry(
                &state.config.secrets_dir(),
                server,
                servers.and_then(|s| s.get(&name)),
                current.get("mcpServers").and_then(|s| s.get(&name)),
                caller_project.as_deref(),
            )?),
        };
        let mut project = current
            .get("projectSettingsOverrides")
            .and_then(|o| o.get(project_id))
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        let mut mcp_servers = project
            .get("mcpServers")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        mcp_servers.shift_remove(&name);
        if let Some(entry) = entry {
            mcp_servers.insert(name.clone(), entry);
        }
        project.insert("mcpServers".into(), Value::Object(mcp_servers));
        let mut overrides = Map::new();
        overrides.insert(project_id.to_owned(), Value::Object(project));
        let mut patch = Map::new();
        patch.insert("projectSettingsOverrides".into(), Value::Object(overrides));
        let saved = state
            .host
            .settings
            .update(&patch, None)
            .await
            .map_err(|_| access::unavailable())?;
        return ok(servers_view(project_servers(&saved, project_id)));
    }
    let config = match server {
        None => Value::Null,
        Some(server) => server_config(
            &state.config.secrets_dir(),
            server,
            current.get("mcpServers").and_then(|s| s.get(&name)),
            caller_project.as_deref(),
        )?,
    };
    // `McpSignIn.saveServer`: a grant left at an address the server newly takes goes first, and
    // one at an address it no longer has goes after the save. Compared with secrets read back.
    let hydrated = state.host.settings.get_hydrated();
    let previous = hydrated
        .get("mcpServers")
        .and_then(|s| s.get(&name))
        .cloned();
    let next = (!config.is_null()).then(|| {
        let mut probe = Map::new();
        probe.insert("mcpServers".into(), json!({ name.clone(): config.clone() }));
        let store = crate::secrets::SecretStore::new(state.config.secrets_dir());
        crate::host::settings_secrets::hydrate(&mut probe, &|key| {
            store
                .get(key)
                .ok()
                .flatten()
                .and_then(|bytes| String::from_utf8(bytes).ok())
        });
        probe["mcpServers"][&name].clone()
    });
    let signed_out = |detail: String| failure("orchestration_error", &detail);
    crate::host::mcp_gateway::before_server_saved(
        state,
        &hydrated,
        &name,
        previous.as_ref(),
        next.as_ref(),
    )
    .await
    .map_err(signed_out)?;
    let mut servers = Map::new();
    servers.insert(name.clone(), config);
    let mut patch = Map::new();
    patch.insert("mcpServers".into(), Value::Object(servers));
    let saved = state
        .host
        .settings
        .update(&patch, None)
        .await
        .map_err(|_| access::unavailable())?;
    crate::host::mcp_gateway::server_saved(
        state,
        &hydrated,
        caller.thread_id.as_deref(),
        &name,
        previous.as_ref(),
        next.as_ref(),
    )
    .await
    .map_err(signed_out)?;
    ok(servers_view(saved.get("mcpServers")))
}

/// `PeerForwarding.links`: this server stores no links.
pub async fn links(state: &SharedState, caller: &Caller) -> ToolResult {
    access::read_caller(state, caller).await?;
    ok(json!({
        "environmentId": state.environment_id,
        "links": [],
        "notListed": NOT_LISTED,
    }))
}

/// `PeerLinks.unlink` with no link stored.
pub async fn unlink(state: &SharedState, caller: &Caller, args: &Value) -> ToolResult {
    writes::environment_writer(state, caller).await?;
    ok(json!({
        "environmentId": args["environmentId"],
        "removed": false,
        "endedThere": false,
    }))
}

/// `PeerLinkRequests.request`, up to the card it would show.
pub async fn link(state: &SharedState, caller: &Caller, args: &Value) -> ToolResult {
    writes::environment_writer(state, caller).await?;
    if caller.thread.is_none() {
        return Err(failure(
            "thread_credential_required",
            "t3_environment_link acts as the calling T3 thread, so it needs an agent running inside T3 Code. This MCP client signed in from outside a thread.",
        ));
    }
    if args.get("url").is_some() && args.get("environmentId").is_some() {
        return Err(invalid(
            "Pass either environmentId or url, not both. Pass neither to let the user pick the machine.",
        ));
    }
    Err(failure(
        "orchestration_error",
        "Linking environments is not available on this server yet.",
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn instructions_cut_on_grapheme_boundaries() {
        assert_eq!(cut_instructions("abc", 4), ("abc".into(), false));
        assert_eq!(cut_instructions("abcdef", 4), ("abcd".into(), true));
        // A flag is two code points; it does not fit in the last one.
        assert_eq!(
            cut_instructions("abc\u{1F1F5}\u{1F1F1}", 4),
            ("abc".into(), true)
        );
    }

    #[test]
    fn psi_reads_the_window() {
        let text = "some avg10=1.50 avg60=0.20 avg300=0.00 total=1\nfull avg10=0.00 avg60=12.00 avg300=0 total=0\n";
        assert_eq!(psi_average(text, "some", "avg10"), Some(1.5));
        assert_eq!(psi_average(text, "full", "avg60"), Some(12.0));
        assert_eq!(grade(Some(12.0), 10.0, 30.0), "elevated");
    }
}
