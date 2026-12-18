//! `mcpGateway.servers` (`McpSignIn.gatewayServers`): every configured MCP server, whether agents
//! could reach it through the gateway, and whether it offers an OAuth sign-in
//! (`McpClientOAuth.status`), with its icon. This server holds no MCP grants, so none reads as
//! signed in.

use std::collections::HashMap;
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};

use futures_util::StreamExt as _;
use serde_json::{Map, Value, json};

const GATEWAY_STATUS_WAIT: Duration = Duration::from_secs(10);
/// `REFERENCE`: `${NAME}` and `${NAME:-default}` as in Claude Code's .mcp.json, `${env:NAME}` as in
/// Cursor's.
static REFERENCE: LazyLock<regex::Regex> = LazyLock::new(|| {
    regex::Regex::new(r"\$\{(?:env:)?([A-Za-z_][A-Za-z0-9_]*)(?::-([^}]*))?\}").expect("pattern")
});

/// The string values of a transport that may name variables, as paths into it.
fn reference_sites(transport: &Value) -> Vec<Vec<Value>> {
    let mut sites: Vec<Vec<Value>> = Vec::new();
    let list = |key: &str| {
        transport[key]
            .as_array()
            .map_or(0, Vec::len)
    };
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

const REQUEST_TIMEOUT: Duration = Duration::from_secs(15);
const DISCOVERY_TTL: Duration = Duration::from_secs(10 * 60);
const MAX_RESPONSE_BYTES: usize = 256 * 1024;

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

fn same_identifier(left: &str, right: &str) -> bool {
    left.strip_suffix('/').unwrap_or(left) == right.strip_suffix('/').unwrap_or(right)
}

fn origin(url: &url::Url) -> String {
    url.origin().ascii_serialization()
}

fn path_suffix(url: &url::Url) -> &str {
    if url.path() == "/" { "" } else { url.path() }
}

fn client() -> reqwest::Client {
    reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(REQUEST_TIMEOUT)
        .build()
        .expect("http client")
}

/// A 200 JSON object body of at most `MAX_RESPONSE_BYTES`.
async fn metadata(client: &reqwest::Client, url: &str) -> Option<Map<String, Value>> {
    let mut response = client
        .get(url)
        .header("accept", "application/json")
        .send()
        .await
        .ok()?;
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await.ok()? {
        body.extend_from_slice(&chunk);
        if body.len() > MAX_RESPONSE_BYTES {
            return None;
        }
    }
    if response.status() != reqwest::StatusCode::OK {
        return None;
    }
    match serde_json::from_slice(&body).ok()? {
        Value::Object(object) => Some(object),
        _ => None,
    }
}

static CHALLENGE: LazyLock<regex::Regex> =
    LazyLock::new(|| regex::Regex::new(r#"(?i)resource_metadata="([^"]+)""#).expect("regex"));

/// Resource metadata named only in a 401 challenge, followed on the server's own origin.
async fn challenged_metadata(
    client: &reqwest::Client,
    resource: &url::Url,
) -> Option<Map<String, Value>> {
    let response = client.get(resource.as_str()).send().await.ok()?;
    let challenge = response
        .headers()
        .get("www-authenticate")
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default();
    let named = CHALLENGE.captures(challenge)?.get(1)?.as_str().to_owned();
    let url = credential_destination(&named)?;
    if response.status() != reqwest::StatusCode::UNAUTHORIZED || origin(&url) != origin(resource) {
        return None;
    }
    metadata(client, url.as_str()).await
}

static DISCOVERED: LazyLock<Mutex<HashMap<String, (Instant, bool)>>> =
    LazyLock::new(Mutex::default);

/// `McpClientOAuth.discover`, reduced to whether it finds a usable sign-in.
async fn discover(client: &reqwest::Client, url: &str) -> bool {
    if let Some((at, found)) = DISCOVERED.lock().expect("discovery cache").get(url)
        && at.elapsed() < DISCOVERY_TTL
    {
        return *found;
    }
    let Some(resource) = credential_destination(url) else {
        return false;
    };
    let base = origin(&resource);
    let protected = match metadata(
        client,
        &format!(
            "{base}/.well-known/oauth-protected-resource{}",
            path_suffix(&resource)
        ),
    )
    .await
    {
        Some(found) => Some(found),
        None => match metadata(
            client,
            &format!("{base}/.well-known/oauth-protected-resource"),
        )
        .await
        {
            Some(found) => Some(found),
            None => challenged_metadata(client, &resource).await,
        },
    };
    let remember = |found: bool| {
        DISCOVERED
            .lock()
            .expect("discovery cache")
            .insert(url.to_owned(), (Instant::now(), found));
        found
    };
    if let Some(named) = protected.as_ref().and_then(|p| p.get("resource")?.as_str())
        && !same_identifier(named, url)
    {
        return remember(false);
    }
    let issuer_text = protected
        .as_ref()
        .and_then(|p| {
            p.get("authorization_servers")?
                .as_array()?
                .first()?
                .as_str()
        })
        .map_or(base, str::to_owned);
    let Some(issuer) = credential_destination(&issuer_text) else {
        return false;
    };
    let issuer_base = origin(&issuer);
    let issuer_path = path_suffix(&issuer);
    let mut auth_server = metadata(
        client,
        &format!("{issuer_base}/.well-known/oauth-authorization-server{issuer_path}"),
    )
    .await;
    if auth_server.is_none() {
        auth_server = metadata(
            client,
            &format!("{issuer_base}/.well-known/openid-configuration{issuer_path}"),
        )
        .await;
    }
    if auth_server.is_none() && !issuer_path.is_empty() {
        auth_server = metadata(
            client,
            &format!("{issuer_base}{issuer_path}/.well-known/openid-configuration"),
        )
        .await;
    }
    // `discoveryFrom`: the metadata names its issuer, and both endpoints are credential-safe.
    let found = auth_server.is_some_and(|server| {
        let endpoint = |key: &str| {
            server
                .get(key)
                .and_then(Value::as_str)
                .and_then(credential_destination)
                .is_some()
        };
        server
            .get("issuer")
            .and_then(Value::as_str)
            .is_some_and(|named| same_identifier(named, issuer.as_str()))
            && endpoint("authorization_endpoint")
            && endpoint("token_endpoint")
    });
    remember(found)
}

/// `McpClientOAuth.status`: "signedOut", "noSignIn" or "unreachable".
async fn status(url: &str) -> &'static str {
    let client = client();
    if discover(&client, url).await {
        return "signedOut";
    }
    if client.head(url).send().await.is_ok() {
        return "noSignIn";
    }
    DISCOVERED.lock().expect("discovery cache").remove(url);
    "unreachable"
}

/// `McpSignIn.serverIcons`: each configured server's icon, without the status checks.
pub async fn server_icons(settings: &Map<String, Value>) -> Value {
    let saved: Vec<(String, Value)> = settings
        .get("mcpServers")
        .and_then(Value::as_object)
        .map(|servers| {
            servers
                .iter()
                .map(|(name, server)| (name.clone(), server.clone()))
                .collect()
        })
        .unwrap_or_default();
    let transports = expanded(&saved).await;
    let found: Vec<Option<(String, String)>> =
        futures_util::stream::iter(saved.into_iter().zip(transports))
            .map(|((name, _), transport)| async move {
                if transport["type"] != "http" {
                    return None;
                }
                let url = transport["url"].as_str().unwrap_or_default();
                super::server_icons::icon_for(url).await.map(|icon| (name, icon))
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

pub async fn servers(settings: &Map<String, Value>) -> Value {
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
    let listed: Vec<Value> = futures_util::stream::iter(saved.into_iter().zip(transports))
        .map(|((name, server), expanded)| async move {
            // Summaries come from the saved config: an expanded one can hold a secret value.
            let transport = &server["transport"];
            let switched_on = server.get("enabled").and_then(Value::as_bool) != Some(false);
            let url = expanded["url"].as_str().unwrap_or_default();
            let unavailable = if expanded["type"] != "http" {
                Some("runs-locally")
            } else if !switched_on {
                Some("turned-off")
            } else if credential_destination(url).is_none() {
                Some("insecure-address")
            } else if enabled {
                None
            } else {
                Some("labs-off")
            };
            let sign_in = if matches!(unavailable, Some("runs-locally" | "insecure-address")) {
                "no-sign-in"
            } else {
                match tokio::time::timeout(GATEWAY_STATUS_WAIT, status(url)).await {
                    Ok("signedOut") => "signed-out",
                    Ok("noSignIn") => "no-sign-in",
                    _ => "unreachable",
                }
            };
            let icon = if expanded["type"] == "http" {
                super::server_icons::icon_for(url).await
            } else {
                None
            };
            let mut entry = Map::new();
            entry.insert("name".into(), json!(name));
            entry.insert(
                "summary".into(),
                json!(super::tools_list::transport_summary(transport)),
            );
            if let Some(icon) = icon {
                entry.insert("icon".into(), json!(icon));
            }
            if let Some(reason) = unavailable {
                entry.insert("unavailable".into(), json!(reason));
            }
            entry.insert("signIn".into(), json!(sign_in));
            Value::Object(entry)
        })
        .buffered(4)
        .collect()
        .await;
    json!({"enabled": enabled, "servers": listed})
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
