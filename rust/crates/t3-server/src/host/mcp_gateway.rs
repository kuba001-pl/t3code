//! `McpSignIn`'s environment half: `mcpGateway.servers` (every configured MCP server, whether
//! agents could reach it through the gateway, T3's own sign-in to it and its icon),
//! `mcpGateway.serverIcons`, and T3's sign-in and sign-out (`mcpGateway.signIn.*`,
//! `mcpGateway.signOut`), with the grants kept by [`super::mcp_client_oauth`].

use std::path::Path;
use std::sync::LazyLock;
use std::time::Duration;

use futures_util::StreamExt as _;
use serde_json::{Map, Value, json};

use super::mcp_client_oauth::{self as oauth, Server};
use super::server_icons::Headers;
use crate::SharedState;
use crate::rpc::Reply;
use crate::workspace::wire::{die, fail, success};

const GATEWAY_STATUS_WAIT: Duration = Duration::from_secs(10);
/// `REFERENCE`: `${NAME}` and `${NAME:-default}` as in Claude Code's .mcp.json, `${env:NAME}` as in
/// Cursor's.
static REFERENCE: LazyLock<regex::Regex> = LazyLock::new(|| {
    regex::Regex::new(r"\$\{(?:env:)?([A-Za-z_][A-Za-z0-9_]*)(?::-([^}]*))?\}").expect("pattern")
});

/// The string values of a transport that may name variables, as paths into it.
fn reference_sites(transport: &Value) -> Vec<Vec<Value>> {
    let mut sites: Vec<Vec<Value>> = Vec::new();
    let list = |key: &str| transport[key].as_array().map_or(0, Vec::len);
    if transport["type"] == "stdio" {
        sites.push(vec![json!("command")]);
        for at in 0..list("args") {
            sites.push(vec![json!("args"), json!(at)]);
        }
        for at in 0..list("env") {
            sites.push(vec![json!("env"), json!(at), json!("value")]);
        }
    } else {
        sites.push(vec![json!("url")]);
        for at in 0..list("headers") {
            sites.push(vec![json!("headers"), json!(at), json!("value")]);
        }
        if transport["oauth"].is_object() {
            sites.push(vec![json!("oauth"), json!("clientId")]);
            if transport["oauth"]["clientSecret"].is_object() {
                sites.push(vec![json!("oauth"), json!("clientSecret"), json!("value")]);
            }
        }
    }
    sites
}

fn site_mut<'a>(value: &'a mut Value, site: &[Value]) -> Option<&'a mut Value> {
    site.iter().try_fold(value, |at, key| match key {
        Value::String(key) => at.get_mut(key.as_str()),
        Value::Number(index) => at.get_mut(usize::try_from(index.as_u64()?).ok()?),
        _ => None,
    })
}

/// `expandEnvironmentReferences` for one server: its transport with each reference replaced, or
/// `None` when it names a variable that isn't set and has no default.
fn expand_references(transport: &Value, lookup: &dyn Fn(&str) -> Option<String>) -> Option<Value> {
    let mut expanded = transport.clone();
    let mut unset = false;
    for site in reference_sites(transport) {
        let Some(Value::String(text)) = site_mut(&mut expanded, &site) else {
            continue;
        };
        let replaced = REFERENCE
            .replace_all(text, |captures: &regex::Captures<'_>| {
                let variable = lookup(&captures[1]);
                if let Some(fallback) = captures.get(2) {
                    // As in a shell, a default also stands in for an empty variable.
                    return match variable {
                        Some(value) if !value.is_empty() => value,
                        _ => fallback.as_str().to_owned(),
                    };
                }
                if variable.is_none() {
                    unset = true;
                }
                variable.unwrap_or_default()
            })
            .into_owned();
        *text = replaced;
    }
    (!unset).then_some(expanded)
}

/// `McpSignIn.expanded`: servers as agents' sessions expand them, so T3 probes the address agents
/// reach; one whose variable isn't set keeps its references.
async fn expanded(saved: &[(String, Value)]) -> Vec<Value> {
    let mut names: Vec<String> = Vec::new();
    for (_, server) in saved {
        let transport = &server["transport"];
        for site in reference_sites(transport) {
            let mut probe = transport.clone();
            if let Some(Value::String(text)) = site_mut(&mut probe, &site) {
                for captures in REFERENCE.captures_iter(text) {
                    if !names.iter().any(|name| name == &captures[1]) {
                        names.push(captures[1].to_owned());
                    }
                }
            }
        }
    }
    let transports = saved.iter().map(|(_, server)| server["transport"].clone());
    if names.is_empty() {
        return transports.collect();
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
    transports
        .map(|transport| expand_references(&transport, &lookup).unwrap_or(transport))
        .collect()
}

fn loopback(host: &str) -> bool {
    let host = host
        .strip_prefix('[')
        .and_then(|h| h.strip_suffix(']'))
        .unwrap_or(host);
    if host == "localhost" || host.ends_with(".localhost") {
        return true;
    }
    match host.parse::<std::net::IpAddr>() {
        Ok(std::net::IpAddr::V4(_)) => host.starts_with("127."),
        Ok(std::net::IpAddr::V6(ip)) => ip.is_loopback(),
        Err(_) => false,
    }
}

/// `parseCredentialDestination`: HTTPS anywhere, plain HTTP only to this machine, no userinfo.
pub fn credential_destination(text: &str) -> Option<url::Url> {
    let url = url::Url::parse(text).ok()?;
    if !url.username().is_empty() || url.password().is_some() {
        return None;
    }
    match url.scheme() {
        "https" => Some(url),
        "http" if url.host_str().is_some_and(loopback) => Some(url),
        _ => None,
    }
}

/// Equal as identifiers: RFC 8414 and 9728 compare them exactly, a trailing slash aside.
pub(crate) fn same_identifier(left: &str, right: &str) -> bool {
    left.strip_suffix('/').unwrap_or(left) == right.strip_suffix('/').unwrap_or(right)
}

/// `environmentServers`: every configured server, switched off ones included so a sign-in they
/// hold can go, expanded and with secrets read back.
struct Environment {
    enabled: bool,
    servers: Vec<Server>,
    switched_on: Vec<bool>,
    summaries: Vec<String>,
}

async fn environment(settings: &Map<String, Value>) -> Environment {
    let enabled = settings
        .get("mcpGatewayEnabled")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let mut saved: Vec<(String, Value)> = settings
        .get("mcpServers")
        .and_then(Value::as_object)
        .map(|servers| {
            servers
                .iter()
                .map(|(name, server)| (name.clone(), server.clone()))
                .collect()
        })
        .unwrap_or_default();
    saved.sort_by(|(left, _), (right, _)| crate::workspace::entries::locale_compare(left, right));
    let transports = expanded(&saved).await;
    Environment {
        enabled,
        switched_on: saved
            .iter()
            .map(|(_, server)| server.get("enabled").and_then(Value::as_bool) != Some(false))
            .collect(),
        // Summaries come from the saved config: an expanded one can hold a variable's secret.
        summaries: saved
            .iter()
            .map(|(_, server)| super::tools_list::transport_summary(&server["transport"]))
            .collect(),
        servers: saved
            .into_iter()
            .zip(transports)
            .map(|((name, _), transport)| Server { name, transport })
            .collect(),
    }
}

fn unavailable_reason(enabled: bool, switched_on: bool, server: &Server) -> Option<&'static str> {
    let url = server.transport["url"].as_str().unwrap_or_default();
    if server.transport["type"] != "http" {
        Some("runs-locally")
    } else if !switched_on {
        Some("turned-off")
    } else if credential_destination(url).is_none() {
        Some("insecure-address")
    } else if enabled {
        None
    } else {
        Some("labs-off")
    }
}

/// `mcpServerVariableRecord`: a header left redacted and empty is not sent.
fn header_record(transport: &Value) -> Headers {
    let mut record: Headers = Vec::new();
    for header in transport["headers"].as_array().into_iter().flatten() {
        let value = header["value"].as_str().unwrap_or_default();
        if header["valueRedacted"] == true && value.is_empty() {
            continue;
        }
        set_header(
            &mut record,
            header["name"].as_str().unwrap_or_default(),
            value,
        );
    }
    record
}

fn set_header(record: &mut Headers, name: &str, value: &str) {
    let name = name.to_lowercase();
    match record.iter_mut().find(|(key, _)| *key == name) {
        Some(entry) => entry.1 = value.to_owned(),
        None => record.push((name, value.to_owned())),
    }
}

/// `iconOf`: signed in, the server is asked for the icon it advertises, as an agent's request
/// would be. The token is fetched outside the icon lookup's time limit, so a refresh isn't cut off.
async fn icon_of(secrets_dir: &Path, server: &Server, holds: bool) -> Option<String> {
    if server.transport["type"] != "http" {
        return None;
    }
    let token = if holds {
        oauth::access_token(secrets_dir, server).await
    } else {
        None
    };
    let headers = token.map(|token| {
        let mut record = header_record(&server.transport);
        set_header(&mut record, "authorization", &format!("Bearer {token}"));
        record
    });
    let url = server.transport["url"].as_str().unwrap_or_default();
    super::server_icons::icon_for(url, headers.as_ref()).await
}

fn holds(secrets_dir: &Path, server: &Server) -> bool {
    server.transport["type"] == "http" && oauth::holds_token(secrets_dir, server)
}

/// `McpSignIn.serverIcons`: each configured server's icon, without the status checks.
pub async fn server_icons(state: &SharedState) -> Value {
    let secrets_dir = state.config.secrets_dir();
    let environment = environment(&state.host.settings.get_hydrated()).await;
    let found: Vec<Option<(String, String)>> = futures_util::stream::iter(environment.servers)
        .map(|server| {
            let secrets_dir = secrets_dir.clone();
            async move {
                let holds = holds(&secrets_dir, &server);
                let icon = icon_of(&secrets_dir, &server, holds).await?;
                Some((server.name, icon))
            }
        })
        .buffered(4)
        .collect()
        .await;
    let icons: Map<String, Value> = found
        .into_iter()
        .flatten()
        .map(|(name, icon)| (name, json!(icon)))
        .collect();
    json!({"icons": icons})
}

/// `McpSignIn.gatewayServers`.
pub async fn servers(state: &SharedState) -> Value {
    let secrets_dir = state.config.secrets_dir();
    let environment = environment(&state.host.settings.get_hydrated()).await;
    let enabled = environment.enabled;
    let listed: Vec<Value> = futures_util::stream::iter(
        environment
            .servers
            .into_iter()
            .zip(environment.switched_on)
            .zip(environment.summaries),
    )
    .map(|((server, switched_on), summary)| {
        let secrets_dir = secrets_dir.clone();
        async move { listing(&secrets_dir, enabled, switched_on, &server, &summary).await }
    })
    .buffered(4)
    .collect()
    .await;
    json!({"enabled": enabled, "servers": listed})
}

async fn listing(
    secrets_dir: &Path,
    enabled: bool,
    switched_on: bool,
    server: &Server,
    summary: &str,
) -> Value {
    let unavailable = unavailable_reason(enabled, switched_on, server);
    // A grant T3 holds is a sign-in, through any outage, and it must stay possible to sign out
    // of. Only without one is the server asked: a status check may refresh a held grant.
    let holds = holds(secrets_dir, server);
    let sign_in = if holds {
        Some("signedIn")
    } else if matches!(unavailable, Some("runs-locally" | "insecure-address")) {
        None
    } else {
        // Too slow to answer reads the same as no answer.
        tokio::time::timeout(GATEWAY_STATUS_WAIT, oauth::status(secrets_dir, server))
            .await
            .unwrap_or(Some("unreachable"))
    };
    let icon = icon_of(secrets_dir, server, holds).await;
    // The icon's token refresh can find the grant revoked and drop it.
    let still_holds = holds && oauth::holds_token(secrets_dir, server);
    let mut entry = Map::new();
    entry.insert("name".into(), json!(server.name));
    entry.insert("summary".into(), json!(summary));
    if let Some(icon) = icon {
        entry.insert("icon".into(), json!(icon));
    }
    if let Some(reason) = unavailable {
        entry.insert("unavailable".into(), json!(reason));
    }
    let sign_in = match sign_in {
        Some("signedIn") if still_holds => "signed-in",
        Some("signedIn" | "signedOut") => "signed-out",
        Some("unreachable") => "unreachable",
        _ => "no-sign-in",
    };
    entry.insert("signIn".into(), json!(sign_in));
    Value::Object(entry)
}

fn sign_in_error(server: &str, detail: impl Into<String>) -> Reply {
    fail(json!({"_tag": "ProviderMcpSignInError", "server": server, "detail": detail.into()}))
}

/// The payload's `McpServerName` (`TrimmedNonEmptyString`, at most 256) and, for completion, its
/// `callbackUrl` (at most 16384).
fn decode(payload: &Value, callback: bool) -> Result<(String, Option<String>), Reply> {
    let Some(object) = payload.as_object() else {
        return Err(die("Expected object"));
    };
    let field = |key: &str, max: usize| -> Result<String, Reply> {
        let Some(value) = object.get(key) else {
            return Err(die(format!("Missing key\n  at [\"{key}\"]")));
        };
        let Some(text) = value.as_str() else {
            return Err(die(format!("Expected string\n  at [\"{key}\"]")));
        };
        let trimmed = text.trim();
        if trimmed.is_empty() {
            return Err(die(format!(
                "Expected a non-blank string\n  at [\"{key}\"]"
            )));
        }
        if trimmed.encode_utf16().count() > max {
            return Err(die(format!(
                "Expected a value with a length of at most {max}\n  at [\"{key}\"]"
            )));
        }
        Ok(trimmed.to_owned())
    };
    let server = field("server", 256)?;
    let callback_url = if callback {
        Some(field("callbackUrl", 16_384)?)
    } else {
        None
    };
    Ok((server, callback_url))
}

/// `gatewayServer`: a server T3 may sign in to for the gateway right now.
async fn gateway_server(state: &SharedState, name: &str) -> Result<Server, Reply> {
    let environment = environment(&state.host.settings.get_hydrated()).await;
    let Some(at) = environment.servers.iter().position(|s| s.name == name) else {
        return Err(sign_in_error(
            name,
            format!("{name} isn't one of this environment's servers."),
        ));
    };
    let server = &environment.servers[at];
    match unavailable_reason(environment.enabled, environment.switched_on[at], server) {
        Some("labs-off") => Err(sign_in_error(
            name,
            "Turn on Labs \u{2192} MCP gateway to sign servers in here.",
        )),
        Some(_) => Err(sign_in_error(
            name,
            format!("T3 Code can't sign {name} in for the gateway."),
        )),
        None => Ok(server.clone()),
    }
}

/// A sign-in turns the server's notice back on, so a later lapse in it is announced again.
async fn restore_notice(state: &SharedState, server: &str) {
    let current = state.host.settings.get();
    let Some(dismissed) = current.get("dismissedMcpSignIns").and_then(Value::as_array) else {
        return;
    };
    if !dismissed.iter().any(|name| name == server) {
        return;
    }
    let kept: Vec<Value> = dismissed
        .iter()
        .filter(|name| *name != server)
        .cloned()
        .collect();
    let mut patch = Map::new();
    patch.insert("dismissedMcpSignIns".into(), Value::Array(kept));
    let _ = state.host.settings.update(&patch, None).await;
}

/// `mcpGateway.signIn.start`, `mcpGateway.signIn.complete` and `mcpGateway.signOut`.
pub async fn sign_in(state: &SharedState, tag: &str, payload: &Value) -> Reply {
    let (name, callback_url) = match decode(payload, tag == "mcpGateway.signIn.complete") {
        Ok(decoded) => decoded,
        Err(reply) => return reply,
    };
    let secrets_dir = state.config.secrets_dir();
    match tag {
        "mcpGateway.signIn.start" => {
            let server = match gateway_server(state, &name).await {
                Ok(server) => server,
                Err(reply) => return reply,
            };
            match oauth::start(&server).await {
                Ok(url) => success(json!({"authorizationUrl": url})),
                Err(error) => sign_in_error(&name, error.detail),
            }
        }
        "mcpGateway.signIn.complete" => {
            let server = match gateway_server(state, &name).await {
                Ok(server) => server,
                Err(reply) => return reply,
            };
            let callback_url = callback_url.unwrap_or_default();
            if let Err(error) = oauth::complete(&secrets_dir, &server, &callback_url).await {
                return sign_in_error(&name, error.detail);
            }
            restore_notice(state, &name).await;
            // This server relays no agent sessions through a gateway, so none reconnects here.
            success(json!({"signedInAt": crate::time::now_iso()}))
        }
        // Labs off doesn't block it: every sign-in needs a way out.
        _ => {
            let environment = environment(&state.host.settings.get_hydrated()).await;
            let Some(server) = environment.servers.iter().find(|s| s.name == name) else {
                return sign_in_error(
                    &name,
                    format!("{name} isn't one of this environment's servers."),
                );
            };
            match oauth::sign_out(&secrets_dir, server).await {
                Ok(()) => success(Value::Null),
                Err(error) => sign_in_error(&name, error.detail),
            }
        }
    }
}

/// One server's transport as agents reach it: `${NAME}` references expanded.
async fn expanded_server(name: &str, transport: &Value) -> Server {
    let transport = expanded(&[(name.to_owned(), json!({"transport": transport}))])
        .await
        .pop()
        .unwrap_or_else(|| transport.clone());
    Server {
        name: name.to_owned(),
        transport,
    }
}

/// `sameAddress`: whether two configs of a server reach the same address once expanded.
async fn same_address(name: &str, left: &Value, right: &Value) -> bool {
    if left["type"] != "http" || right["type"] != "http" {
        return false;
    }
    if left["url"] == right["url"] {
        return true;
    }
    let (a, b) = (
        expanded_server(name, left).await,
        expanded_server(name, right).await,
    );
    a.transport["type"] == "http"
        && b.transport["type"] == "http"
        && a.transport["url"] == b.transport["url"]
}

/// `projectUses`: whether a project's own server of this name sits at this address and can use
/// T3's grant there.
async fn project_uses(
    secrets_dir: &Path,
    current: &Map<String, Value>,
    name: &str,
    transport: &Value,
) -> bool {
    let projects: Vec<Value> = current
        .get("projectSettingsOverrides")
        .and_then(Value::as_object)
        .into_iter()
        .flat_map(|overrides| overrides.values())
        .filter_map(|overrides| {
            let own = overrides.get("mcpServers")?.get(name)?.get("transport")?;
            (own["type"] == "http").then(|| own.clone())
        })
        .collect();
    if projects.is_empty() || transport["type"] != "http" {
        return false;
    }
    let url = expanded_server(name, transport).await.transport["url"].clone();
    for project in &projects {
        let server = expanded_server(name, project).await;
        if server.transport["type"] == "http"
            && server.transport["url"] == url
            && oauth::holds_token(secrets_dir, &server)
        {
            return true;
        }
    }
    false
}

/// `beforeServerSaved`: a grant T3 holds at an address the server newly takes is left over, such
/// as from a removal whose sign-out failed. It goes first, so a failure stops the save. `current`
/// and the configs have their secrets read back.
pub async fn before_server_saved(
    state: &SharedState,
    current: &Map<String, Value>,
    name: &str,
    previous: Option<&Value>,
    next: Option<&Value>,
) -> Result<(), String> {
    let secrets_dir = state.config.secrets_dir();
    let Some(after) = next.map(|config| &config["transport"]) else {
        return Ok(());
    };
    if after["type"] != "http" {
        return Ok(());
    }
    if let Some(before) = previous.map(|config| &config["transport"])
        && same_address(name, before, after).await
    {
        return Ok(());
    }
    // A project's own server there shares the grant, which is then in use, not left over.
    if project_uses(&secrets_dir, current, name, after).await {
        return Ok(());
    }
    let added = expanded_server(name, after).await;
    if !oauth::holds_token(&secrets_dir, &added) {
        return Ok(());
    }
    oauth::sign_out(&secrets_dir, &added)
        .await
        .map_err(|error| {
            format!(
                "Couldn't clear an old sign-in for this address: {}",
                error.detail
            )
        })
}

/// `serverSaved`'s grant half: a removed or moved server's grant at its old address goes, unless
/// a project's own server there still uses it. This server routes no agents through a gateway,
/// so no relay ends and no sign-in notice is announced.
pub async fn server_saved(
    state: &SharedState,
    current: &Map<String, Value>,
    name: &str,
    previous: Option<&Value>,
    next: Option<&Value>,
) -> Result<(), String> {
    let secrets_dir = state.config.secrets_dir();
    let Some(before) = previous.map(|config| &config["transport"]) else {
        return Ok(());
    };
    if before["type"] != "http" {
        return Ok(());
    }
    let moved = match next.map(|config| &config["transport"]) {
        None => true,
        Some(after) => !same_address(name, before, after).await,
    };
    if !moved || project_uses(&secrets_dir, current, name, before).await {
        return Ok(());
    }
    let previous = expanded_server(name, before).await;
    oauth::sign_out(&secrets_dir, &previous)
        .await
        .map_err(|error| {
            format!(
                "Saved, but T3 Code couldn't sign out of the old address: {}",
                error.detail
            )
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn credentials_go_to_https_or_this_machine() {
        assert!(credential_destination("https://mcp.example.com/mcp").is_some());
        assert!(credential_destination("http://127.0.0.2:9/mcp").is_some());
        assert!(credential_destination("http://app.localhost/mcp").is_some());
        assert!(credential_destination("http://[::1]:9/").is_some());
        assert!(credential_destination("http://mcp.example.com/mcp").is_none());
        assert!(credential_destination("https://user:pw@mcp.example.com/").is_none());
        assert!(credential_destination("not a url").is_none());
    }
}
