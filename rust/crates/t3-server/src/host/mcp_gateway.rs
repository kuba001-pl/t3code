//! `mcpGateway.servers` (`McpSignIn.gatewayServers`): every configured MCP server, whether agents
//! could reach it through the gateway, and whether it offers an OAuth sign-in
//! (`McpClientOAuth.status`). This server holds no MCP grants, so none reads as signed in.

use std::collections::HashMap;
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};

use futures_util::StreamExt as _;
use serde_json::{Map, Value, json};

const GATEWAY_STATUS_WAIT: Duration = Duration::from_secs(10);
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
    if let Some((at, found)) = DISCOVERED.lock().expect("discovery cache").get(url) {
        if at.elapsed() < DISCOVERY_TTL {
            return *found;
        }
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
    if let Some(named) = protected.as_ref().and_then(|p| p.get("resource")?.as_str()) {
        if !same_identifier(named, url) {
            return remember(false);
        }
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
    let listed: Vec<Value> = futures_util::stream::iter(saved)
        .map(|(name, server)| async move {
            let transport = &server["transport"];
            let switched_on = server.get("enabled").and_then(Value::as_bool) != Some(false);
            let url = transport["url"].as_str().unwrap_or_default();
            let unavailable = if transport["type"] != "http" {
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
            let mut entry = Map::new();
            entry.insert("name".into(), json!(name));
            entry.insert(
                "summary".into(),
                json!(super::tools_list::transport_summary(transport)),
            );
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
