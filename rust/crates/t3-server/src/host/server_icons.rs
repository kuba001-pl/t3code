//! `McpServerIcons`: MCP server icons for Settings -> Tools, sent as data URLs so clients load no
//! arbitrary hosts. A server T3 is signed in to is asked for the icon it advertises
//! (`serverInfo.icons` from MCP `initialize`); otherwise, or failing that, the configured
//! address's favicon: its own origin's, then its registrable domain's on the default port.

use std::collections::HashMap;
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};

use base64::Engine as _;

/// Kept small: every icon travels with each listing.
const MAX_ICON_BYTES: usize = 24 * 1024;
const MAX_REDIRECTS: usize = 2;
const LOOKUP_TIMEOUT: Duration = Duration::from_secs(4);
const FOUND_TTL: Duration = Duration::from_secs(6 * 60 * 60);
const MISSING_TTL: Duration = Duration::from_secs(10 * 60);

/// tldts's flat public-suffix trie: per node its rule flags and its edges by label.
struct SuffixTrie {
    rules_root: usize,
    exceptions_root: usize,
    flags: Vec<u8>,
    edges: Vec<HashMap<String, usize>>,
}

const ICANN: u8 = 1;
const PRIVATE: u8 = 2;

static TRIE: LazyLock<SuffixTrie> = LazyLock::new(|| {
    let mut lines = include_str!("public_suffix_trie.txt")
        .lines()
        .filter(|line| !line.starts_with('#'));
    let roots: Vec<usize> = lines
        .next()
        .unwrap_or_default()
        .split(' ')
        .filter_map(|n| n.parse().ok())
        .collect();
    let mut flags = Vec::new();
    let mut edges = Vec::new();
    for line in lines {
        let mut parts = line.split(' ');
        flags.push(parts.next().and_then(|f| f.parse().ok()).unwrap_or(0));
        edges.push(
            parts
                .filter_map(|edge| {
                    let (label, child) = edge.rsplit_once(':')?;
                    Some((label.to_owned(), child.parse().ok()?))
                })
                .collect(),
        );
    }
    SuffixTrie {
        rules_root: roots.first().copied().unwrap_or(0),
        exceptions_root: roots.get(1).copied().unwrap_or(0),
        flags,
        edges,
    }
});

impl SuffixTrie {
    /// `walk`: labels right to left from `root`, one path (an exact label, else `*`), keeping the
    /// deepest node with a rule and where its labels start and end.
    fn walk(&self, hostname: &str, root: usize, mask: u8) -> Option<(usize, usize, usize)> {
        let mut node = root;
        let mut matched = None;
        let mut end = hostname.len();
        let labels: Vec<(usize, &str)> = {
            let mut out = Vec::new();
            let mut start = 0;
            for (at, c) in hostname.char_indices() {
                if c == '.' {
                    out.push((start, &hostname[start..at]));
                    start = at + 1;
                }
            }
            out.push((start, &hostname[start..]));
            out
        };
        for &(start, label) in labels.iter().rev() {
            let edges = &self.edges[node];
            let Some(&child) = edges.get(label).or_else(|| edges.get("*")) else {
                return matched;
            };
            node = child;
            if self.flags[node] & mask != 0 {
                matched = Some((node, start, end));
            }
            end = start.saturating_sub(1);
        }
        matched
    }

    /// `suffixLookup` with private domains allowed: the public suffix and whether a listed rule
    /// (ICANN or private) gave it.
    fn suffix<'a>(&self, hostname: &'a str) -> (&'a str, bool) {
        let mask = ICANN | PRIVATE;
        if let Some((node, _, end)) = self.walk(hostname, self.exceptions_root, mask) {
            return (
                hostname.get(end + 1..).unwrap_or_default(),
                self.flags[node] != 0,
            );
        }
        if let Some((node, start, _)) = self.walk(hostname, self.rules_root, mask) {
            return (&hostname[start..], self.flags[node] != 0);
        }
        let suffix = hostname.rsplit_once('.').map_or(hostname, |(_, last)| last);
        (suffix, false)
    }
}

fn valid_ascii(c: u32) -> bool {
    (97..=122).contains(&c) || (48..=57).contains(&c) || c > 127
}

/// tldts `isValidHostname`, by UTF-16 code unit as in JavaScript.
fn valid_hostname(hostname: &str) -> bool {
    let units: Vec<u32> = hostname.encode_utf16().map(u32::from).collect();
    let len = units.len();
    if len == 0 || len > 255 {
        return false;
    }
    if !valid_ascii(units[0]) && units[0] != 46 && units[0] != 95 {
        return false;
    }
    let mut last_dot: isize = -1;
    let mut last: u32 = u32::MAX;
    for (i, &c) in units.iter().enumerate() {
        if c == 46 {
            if i as isize - last_dot > 64 || last == 46 || last == 45 {
                return false;
            }
            last_dot = i as isize;
        } else if !(valid_ascii(c) || c == 45 || c == 95) || (c == 45 && last == 46) {
            return false;
        }
        last = c;
    }
    len as isize - last_dot - 1 <= 63 && last != 45
}

/// tldts `isIp`: probably IPv6 (hex digits and a colon, maybe bracketed), or a dotted quad.
fn is_ip(hostname: &str) -> bool {
    let inner = hostname.strip_prefix('[').unwrap_or(hostname);
    let inner = inner.strip_suffix(']').unwrap_or(inner);
    let ipv6 = hostname.len() >= 3
        && inner.len() <= 39
        && inner.contains(':')
        && inner.chars().all(|c| c == ':' || c.is_ascii_hexdigit());
    let ipv4 = (7..=15).contains(&hostname.len())
        && hostname.chars().all(|c| c == '.' || c.is_ascii_digit())
        && hostname.matches('.').count() == 3
        && !hostname.starts_with('.')
        && !hostname.ends_with('.');
    ipv6 || ipv4
}

/// `parse(hostname, { allowPrivateDomains: true })`'s `domain`, when a listed rule gave its suffix.
fn registrable_domain(hostname: &str) -> Option<String> {
    if !valid_hostname(hostname) {
        // Only a bracketed IPv6 address reaches here from a parsed URL, and it has no domain.
        return None;
    }
    let host = hostname.trim_end_matches('.');
    let host = if host.is_empty() { hostname } else { host };
    if is_ip(host) || (host != hostname && !valid_hostname(host)) {
        return None;
    }
    let (suffix, listed) = TRIE.suffix(host);
    if !listed {
        return None;
    }
    let leading = host.len() - host.trim_start_matches('.').len();
    if suffix.len() == host.len() - leading {
        return None;
    }
    let before = host.len().checked_sub(suffix.len() + 2)?;
    Some(match host[..=before].rfind('.') {
        Some(dot) => host[dot + 1..].to_owned(),
        None => host.to_owned(),
    })
}

/// `faviconCandidates`: the server's own address, port included, then its registrable domain on
/// the default port (never a public suffix such as `co.uk`).
pub fn favicon_candidates(url: &url::Url) -> Vec<String> {
    let host = url.host_str().unwrap_or_default();
    let authority = match url.port() {
        Some(port) => format!("{host}:{port}"),
        None => host.to_owned(),
    };
    let own = format!("{}://{authority}/favicon.ico", url.scheme());
    match registrable_domain(host) {
        Some(domain) => {
            let fallback = format!("{}://{domain}/favicon.ico", url.scheme());
            if fallback == own {
                vec![own]
            } else {
                vec![own, fallback]
            }
        }
        None => vec![own],
    }
}

fn client() -> reqwest::Client {
    crate::http_client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .expect("http client")
}

/// `initialize` goes through plain `fetch`, which follows redirects (20 at most), dropping the
/// authorization header when one leaves the origin.
fn following() -> reqwest::Client {
    crate::http_client::builder()
        .redirect(reqwest::redirect::Policy::limited(20))
        .build()
        .expect("http client")
}

/// `InitializeResult`'s decode (Effect's `McpSchema`): optional fields absent or of their type, and
/// objects checked one level into the capabilities.
fn initialize_result_valid(result: &serde_json::Value) -> bool {
    use serde_json::Value;
    let object = |value: &Value| value.is_object();
    let optional = |parent: &Value, key: &str, check: &dyn Fn(&Value) -> bool| {
        parent.get(key).is_none_or(check)
    };
    let flags = |value: &Value, keys: &[&str]| {
        value.is_object()
            && keys
                .iter()
                .all(|key| optional(value, key, &Value::is_boolean))
    };
    let strings = |value: &Value| {
        value
            .as_array()
            .is_some_and(|all| all.iter().all(Value::is_string))
    };
    let icon = |value: &Value| {
        value["src"].is_string()
            && optional(value, "mimeType", &Value::is_string)
            && optional(value, "sizes", &strings)
            && optional(value, "theme", &|theme| theme == "light" || theme == "dark")
    };
    let capabilities = &result["capabilities"];
    let info = &result["serverInfo"];
    object(result)
        && optional(result, "_meta", &object)
        && result["protocolVersion"].is_string()
        && object(capabilities)
        && optional(capabilities, "experimental", &|value| {
            value
                .as_object()
                .is_some_and(|all| all.values().all(Value::is_object))
        })
        && optional(capabilities, "extensions", &object)
        && optional(capabilities, "logging", &object)
        && optional(capabilities, "completions", &object)
        && optional(capabilities, "prompts", &|value| {
            flags(value, &["listChanged"])
        })
        && optional(capabilities, "resources", &|value| {
            flags(value, &["subscribe", "listChanged"])
        })
        && optional(capabilities, "tools", &|value| {
            flags(value, &["listChanged"])
        })
        && object(info)
        && info["name"].is_string()
        && info["version"].is_string()
        && ["title", "description", "websiteUrl"]
            .iter()
            .all(|key| optional(info, key, &Value::is_string))
        && optional(info, "icons", &|value| {
            value.as_array().is_some_and(|all| all.iter().all(icon))
        })
        && optional(result, "instructions", &Value::is_string)
}

/// An image at this address as a data URL; anything else, or too large, is none. Redirects are
/// followed only within the origin they came from.
/// `headers` go only with requests to the address's own origin, which redirects keep to.
async fn image(
    client: &reqwest::Client,
    address: &str,
    headers: Option<&Headers>,
) -> Option<String> {
    let mut url = url::Url::parse(address).ok()?;
    for _ in 0..=MAX_REDIRECTS {
        let mut request = client.get(url.as_str());
        for (name, value) in headers.into_iter().flatten() {
            request = request.header(name, value);
        }
        let mut response = request.send().await.ok()?;
        let status = response.status().as_u16();
        if (300..400).contains(&status)
            && let Some(location) = response.headers().get(reqwest::header::LOCATION)
        {
            let next = url.join(location.to_str().ok()?).ok()?;
            if next.origin() != url.origin() {
                return None;
            }
            url = next;
            continue;
        }
        let kind = response
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or_default()
            .split(';')
            .next()
            .unwrap_or_default()
            .trim()
            .to_lowercase();
        // The `.ico` name stands in for a type only when the server names none of its own.
        let untyped_ico =
            url.path().ends_with(".ico") && (kind.is_empty() || kind == "application/octet-stream");
        if status != 200 || !(kind.starts_with("image/") || untyped_ico) {
            return None;
        }
        let mut bytes = Vec::new();
        while let Some(chunk) = response.chunk().await.ok()? {
            bytes.extend_from_slice(&chunk);
            if bytes.len() > MAX_ICON_BYTES {
                return None;
            }
        }
        if bytes.is_empty() {
            return None;
        }
        let mime = if kind.starts_with("image/") {
            kind
        } else {
            "image/x-icon".to_owned()
        };
        return Some(format!(
            "data:{mime};base64,{}",
            base64::engine::general_purpose::STANDARD.encode(&bytes)
        ));
    }
    None
}

/// Header names lowercased, as Effect's HTTP client sends them: a later name replaces an earlier.
pub type Headers = Vec<(String, String)>;

const PROTOCOL_VERSION: &str = "2025-11-25";
const CLOSE_TIMEOUT: Duration = Duration::from_secs(5);

/// One JSON-RPC message from an MCP response: a JSON body, or the first SSE event that answers.
async fn rpc_message(response: reqwest::Response, id: Option<i64>) -> Option<serde_json::Value> {
    let kind = response
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default()
        .split(';')
        .next()
        .unwrap_or_default()
        .trim()
        .to_lowercase();
    let text = response.text().await.ok()?;
    let answers = |message: &serde_json::Value| {
        id.is_none_or(|id| message.get("id") == Some(&serde_json::json!(id)))
            && (message.get("result").is_some() || message.get("error").is_some())
    };
    match kind.as_str() {
        "application/json" => serde_json::from_str(&text).ok().filter(answers),
        "text/event-stream" => text
            .split("\n\n")
            .filter_map(|event| {
                let data: Vec<&str> = event
                    .lines()
                    .filter_map(|line| line.strip_prefix("data:"))
                    .map(|data| data.strip_prefix(' ').unwrap_or(data))
                    .collect();
                (!data.is_empty()).then(|| data.join("\n"))
            })
            .filter_map(|data| serde_json::from_str(&data).ok())
            .find(answers),
        _ => None,
    }
}

/// The first icon `initialize` advertises, from a session that closes as soon as it's read.
async fn advertised(client: &reqwest::Client, url: &url::Url, headers: &Headers) -> Option<String> {
    let post = |body: serde_json::Value, session: Option<&str>| {
        let mut request = client.post(url.as_str());
        for (name, value) in headers {
            request = request.header(name, value);
        }
        request = request
            .header("accept", "application/json, text/event-stream")
            .header("mcp-protocol-version", PROTOCOL_VERSION)
            .header("content-type", "application/json");
        if let Some(session) = session {
            request = request.header("mcp-session-id", session);
        }
        request.body(body.to_string())
    };
    let initialize = serde_json::json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {
            "protocolVersion": PROTOCOL_VERSION,
            "capabilities": {},
            "clientInfo": {"name": "t3-code", "version": "1.0.0"},
        },
    });
    let response = post(initialize, None).send().await.ok()?;
    if !response.status().is_success() {
        return None;
    }
    let session = response
        .headers()
        .get("mcp-session-id")
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned);
    let result = async {
        let message = rpc_message(response, Some(1)).await?;
        let result = message.get("result")?;
        if !initialize_result_valid(result) || result["protocolVersion"] != PROTOCOL_VERSION {
            return None;
        }
        let info = result.get("serverInfo");
        let notified = post(
            serde_json::json!({"jsonrpc": "2.0", "method": "notifications/initialized"}),
            session.as_deref(),
        )
        .send()
        .await
        .ok()?;
        if !notified.status().is_success() {
            return None;
        }
        Some(
            info.and_then(|info| info["icons"][0]["src"].as_str())
                .map(str::to_owned),
        )
    }
    .await;
    // Explicitly terminate the session (MCP 2025-11-25 session management).
    if let Some(session) = &session {
        let mut request = client.delete(url.as_str());
        for (name, value) in headers {
            request = request.header(name, value);
        }
        let close = request
            .header("accept", "application/json, text/event-stream")
            .header("mcp-protocol-version", PROTOCOL_VERSION)
            .header("mcp-session-id", session)
            .send();
        let _ = tokio::time::timeout(CLOSE_TIMEOUT, close).await;
    }
    result.flatten()
}

/// An advertised icon T3 may fetch: inline data, or an address on the server's own origin.
async fn advertised_image(
    client: &reqwest::Client,
    server: &url::Url,
    source: &str,
    headers: &Headers,
) -> Option<String> {
    if source.starts_with("data:image/") {
        return (source.encode_utf16().count() <= MAX_ICON_BYTES * 4 / 3 + 64)
            .then(|| source.to_owned());
    }
    let address = server.join(source).ok()?;
    if address.origin() != server.origin() {
        return None;
    }
    image(client, address.as_str(), Some(headers)).await
}

/// When each address was looked up, and the icon it had.
type IconCache = HashMap<String, (Instant, Option<String>)>;

static CACHE: LazyLock<Mutex<IconCache>> = LazyLock::new(Default::default);

/// `iconFor`: a data URL for the server at this address, or none. `headers` are the ones an MCP
/// request to it carries once signed in, T3's token included: with them, its advertised icon
/// comes first.
pub async fn icon_for(url: &str, headers: Option<&Headers>) -> Option<String> {
    // Signed in or not finds a different icon, so each has its own entry.
    let key = format!(
        "{}\n{url}",
        if headers.is_none() {
            "public"
        } else {
            "signed-in"
        }
    );
    if let Some((at, icon)) = CACHE.lock().expect("icon cache").get(&key) {
        let ttl = if icon.is_none() {
            MISSING_TTL
        } else {
            FOUND_TTL
        };
        if at.elapsed() < ttl {
            return icon.clone();
        }
    }
    // Only addresses T3 would contact for the server itself.
    let destination = super::mcp_gateway::credential_destination(url)?;
    let lookup = async {
        let client = client();
        if let Some(headers) = headers
            && let Some(source) = advertised(&following(), &destination, headers).await
            && let Some(icon) = advertised_image(&client, &destination, &source, headers).await
        {
            return Some(icon);
        }
        for candidate in favicon_candidates(&destination) {
            if let Some(icon) = image(&client, &candidate, None).await {
                return Some(icon);
            }
        }
        None
    };
    // The whole lookup, body reads included: a server that stalls gets no icon, not a hung list.
    let icon = tokio::time::timeout(LOOKUP_TIMEOUT, lookup)
        .await
        .ok()
        .flatten();
    CACHE
        .lock()
        .expect("icon cache")
        .insert(key, (Instant::now(), icon.clone()));
    icon
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Node's `faviconCandidates` for the same addresses (`tests/fixtures/favicon_candidates.json`).
    #[test]
    fn favicon_candidates_match_node() {
        let fixture: serde_json::Value =
            serde_json::from_str(include_str!("../../tests/fixtures/favicon_candidates.json"))
                .unwrap();
        for case in fixture.as_array().unwrap() {
            let url = case["url"].as_str().unwrap();
            let expected: Vec<String> = serde_json::from_value(case["candidates"].clone()).unwrap();
            assert_eq!(
                favicon_candidates(&url::Url::parse(url).unwrap()),
                expected,
                "{url}"
            );
        }
    }
}
