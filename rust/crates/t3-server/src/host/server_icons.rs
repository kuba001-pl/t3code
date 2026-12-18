//! `McpServerIcons`: MCP server icons for Settings -> Tools, sent as data URLs so clients load no
//! arbitrary hosts. This server holds no MCP sign-ins, so an icon is always the configured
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
    reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .expect("http client")
}

/// An image at this address as a data URL; anything else, or too large, is none. Redirects are
/// followed only within the origin they came from.
async fn image(client: &reqwest::Client, address: &str) -> Option<String> {
    let mut url = url::Url::parse(address).ok()?;
    for _ in 0..=MAX_REDIRECTS {
        let mut response = client.get(url.as_str()).send().await.ok()?;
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

/// When each address was looked up, and the icon it had.
type IconCache = HashMap<String, (Instant, Option<String>)>;

static CACHE: LazyLock<Mutex<IconCache>> = LazyLock::new(Default::default);

/// `iconFor` without a sign-in: a data URL for the server at this address, or none.
pub async fn icon_for(url: &str) -> Option<String> {
    let key = format!("public\n{url}");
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
        for candidate in favicon_candidates(&destination) {
            if let Some(icon) = image(&client, &candidate).await {
                return Some(icon);
            }
        }
        None
    };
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
