//! The ACP Registry catalog (`@t3tools/provider-acp-registry/server/AcpRegistrySupport`): the
//! public index of ACP agents, fetched over HTTPS, validated entry by entry, cached on disk for
//! when the network fails, and searched for `server.searchAcpRegistry`.

use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use serde_json::{Map, Value, json};

const ACP_REGISTRY_URL: &str =
    "https://cdn.agentclientprotocol.com/registry/v1/latest/registry.json";
const MAX_REGISTRY_BYTES: usize = 1024 * 1024;
const MAX_AGENTS: usize = 512;
const DEFAULT_SEARCH_LIMIT: usize = 20;
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
const SEARCH_MAX_AGE: Duration = Duration::from_secs(5 * 60);

/// `AcpRegistryOperationError`.
pub(crate) fn operation_error(reason: &str, message: &str) -> Value {
    json!({"_tag": "AcpRegistryOperationError", "reason": reason, "message": message})
}

#[derive(Default)]
struct RegistryState {
    index: Option<Value>,
    fetched_at: Option<Instant>,
}

fn state() -> &'static tokio::sync::Mutex<RegistryState> {
    static STATE: OnceLock<tokio::sync::Mutex<RegistryState>> = OnceLock::new();
    STATE.get_or_init(Default::default)
}

fn registry_url() -> String {
    ACP_REGISTRY_URL.to_owned()
}

fn trimmed(value: &Value, max: usize) -> Option<String> {
    let text = value.as_str()?.trim();
    (!text.is_empty() && text.chars().count() <= max).then(|| text.to_owned())
}

fn bounded(value: &Value, max: usize) -> Option<String> {
    let text = value.as_str()?;
    (text.chars().count() <= max).then(|| text.to_owned())
}

pub(crate) fn matches_id(text: &str) -> bool {
    let mut chars = text.chars();
    text.chars().count() <= 128
        && chars
            .next()
            .is_some_and(|c| c.is_ascii_lowercase() || c.is_ascii_digit())
        && chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || "._-".contains(c))
}

fn valid_version(text: &str) -> bool {
    let mut chars = text.chars();
    chars.next().is_some_and(|c| c.is_ascii_alphanumeric())
        && chars.all(|c| c.is_ascii_alphanumeric() || "._+-".contains(c))
}

/// `HttpsUrl`: absolute, HTTPS, no embedded credentials, at most 2048 characters.
fn https_url(value: &Value) -> Option<String> {
    let text = value.as_str()?;
    if text.chars().count() > 2_048 {
        return None;
    }
    let url = reqwest::Url::parse(text).ok()?;
    (url.scheme() == "https" && url.username().is_empty() && url.password().is_none())
        .then(|| text.to_owned())
}

/// `EXACT_RUNNER_VERSION`.
fn exact_runner_version(text: &str) -> bool {
    let text = text.strip_prefix(['v', 'V']).unwrap_or(text);
    let (core, rest) = match text.find(['-', '+']) {
        Some(at) => (&text[..at], &text[at..]),
        None => (text, ""),
    };
    let parts: Vec<&str> = core.split('.').collect();
    if parts.len() != 3
        || parts
            .iter()
            .any(|p| p.is_empty() || !p.chars().all(|c| c.is_ascii_digit()))
    {
        return false;
    }
    let ident = |s: &str| {
        !s.is_empty()
            && s.chars()
                .all(|c| c.is_ascii_alphanumeric() || ".-".contains(c))
    };
    match rest.split_once('+') {
        Some((pre, build)) => {
            (pre.is_empty() || (pre.starts_with('-') && ident(&pre[1..]))) && ident(build)
        }
        None => rest.is_empty() || (rest.starts_with('-') && ident(&rest[1..])),
    }
}

fn npx_package(text: &str) -> bool {
    let Some(at) = text.rfind('@').filter(|at| *at > 0) else {
        return false;
    };
    let (name, version) = (&text[..at], &text[at + 1..]);
    let name_ok = if let Some(scoped) = name.strip_prefix('@') {
        scoped.split_once('/').is_some_and(|(scope, rest)| {
            !scope.is_empty()
                && !scope.contains(['/', '@'])
                && !scope.contains(char::is_whitespace)
                && !rest.is_empty()
                && !rest.contains('@')
                && !rest.contains(char::is_whitespace)
        })
    } else {
        let lower = name.to_lowercase();
        let mut chars = lower.chars();
        chars.next().is_some_and(|c| c.is_ascii_alphanumeric())
            && chars.all(|c| c.is_ascii_alphanumeric() || "._-".contains(c))
    };
    name_ok && exact_runner_version(version)
}

fn uvx_package(text: &str) -> bool {
    let (name, version) = if let Some(at) = text.rfind("==") {
        (&text[..at], &text[at + 2..])
    } else if let Some(at) = text.rfind('@') {
        (&text[..at], &text[at + 1..])
    } else {
        return false;
    };
    let lower = name.to_lowercase();
    let mut chars = lower.chars();
    chars.next().is_some_and(|c| c.is_ascii_alphanumeric())
        && chars.all(|c| c.is_ascii_alphanumeric() || "._-".contains(c))
        && exact_runner_version(version)
}

fn args_env(source: &Value, out: &mut Map<String, Value>) -> Option<()> {
    if let Some(args) = source.get("args") {
        let args = args.as_array()?;
        if args.len() > 64 {
            return None;
        }
        let args: Option<Vec<Value>> = args
            .iter()
            .map(|a| bounded(a, 1_024).map(Value::String))
            .collect();
        out.insert("args".into(), Value::Array(args?));
    }
    if let Some(env) = source.get("env") {
        let env = env.as_object()?;
        let mut checked = Map::new();
        for (key, value) in env {
            if key.chars().count() > 256 {
                return None;
            }
            checked.insert(key.clone(), Value::String(bounded(value, 1_024)?));
        }
        out.insert("env".into(), Value::Object(checked));
    }
    Some(())
}

/// `decodeRegistryAgent`: the agent as the schema decodes it, or `None` for an invalid entry.
fn decode_agent(candidate: &Value) -> Option<Value> {
    let mut agent = Map::new();
    let id = candidate["id"].as_str().filter(|id| matches_id(id))?;
    agent.insert("id".into(), json!(id));
    agent.insert("name".into(), json!(trimmed(&candidate["name"], 160)?));
    let version = trimmed(&candidate["version"], 128).filter(|v| valid_version(v))?;
    agent.insert("version".into(), json!(version));
    agent.insert(
        "description".into(),
        json!(bounded(&candidate["description"], 1_024)?),
    );
    if let Some(authors) = candidate.get("authors") {
        let authors = authors.as_array()?;
        if authors.len() > 16 {
            return None;
        }
        let authors: Option<Vec<Value>> = authors
            .iter()
            .map(|a| bounded(a, 256).map(Value::String))
            .collect();
        agent.insert("authors".into(), Value::Array(authors?));
    }
    if let Some(license) = candidate.get("license") {
        agent.insert("license".into(), json!(bounded(license, 128)?));
    }
    for key in ["website", "repository", "icon"] {
        if let Some(url) = candidate.get(key) {
            agent.insert(key.into(), json!(https_url(url)?));
        }
    }
    let source = candidate["distribution"].as_object()?;
    let mut distribution = Map::new();
    if let Some(binary) = source.get("binary") {
        let mut targets = Map::new();
        for (target, entry) in binary.as_object()? {
            let mut out = Map::new();
            out.insert("archive".into(), json!(https_url(&entry["archive"])?));
            out.insert("cmd".into(), json!(bounded(&entry["cmd"], 1_024)?));
            if let Some(sha) = entry.get("sha256") {
                let sha = sha.as_str()?;
                if sha.len() != 64 || !sha.chars().all(|c| c.is_ascii_hexdigit()) {
                    return None;
                }
                out.insert("sha256".into(), json!(sha));
            }
            args_env(entry, &mut out)?;
            targets.insert(target.clone(), Value::Object(out));
        }
        distribution.insert("binary".into(), Value::Object(targets));
    }
    for (kind, check) in [
        ("npx", npx_package as fn(&str) -> bool),
        ("uvx", uvx_package),
    ] {
        if let Some(entry) = source.get(kind) {
            let package = entry["package"]
                .as_str()
                .filter(|p| p.chars().count() <= 256 && check(p))?;
            let mut out = Map::new();
            out.insert("package".into(), json!(package));
            args_env(entry, &mut out)?;
            distribution.insert(kind.into(), Value::Object(out));
        }
    }
    agent.insert("distribution".into(), Value::Object(distribution));
    Some(Value::Object(agent))
}

/// `decodeRegistryText`.
fn decode_index(text: &str) -> Result<Value, Value> {
    let decoded: Value = serde_json::from_str(text).map_err(|_| {
        operation_error(
            "registry_unavailable",
            "ACP Registry returned invalid JSON.",
        )
    })?;
    let invalid = || {
        operation_error(
            "registry_unavailable",
            "ACP Registry returned an invalid index.",
        )
    };
    let version = trimmed(&decoded["version"], 128)
        .filter(|v| valid_version(v))
        .ok_or_else(invalid)?;
    let agents = decoded["agents"]
        .as_array()
        .filter(|a| a.len() <= MAX_AGENTS)
        .ok_or_else(invalid)?;
    let valid: Vec<Value> = agents.iter().filter_map(decode_agent).collect();
    if valid.len() < agents.len() {
        eprintln!(
            "acp registry: ignored {} invalid entries",
            agents.len() - valid.len()
        );
    }
    Ok(json!({"version": version, "agents": valid}))
}

fn cache_path(cache_dir: &Path) -> PathBuf {
    cache_dir.join("acp-registry").join("registry.json")
}

async fn fetch_index(cache_dir: &Path) -> Result<Value, Value> {
    let url = registry_url();
    let unavailable = || {
        operation_error(
            "registry_unavailable",
            &format!("Could not fetch ACP Registry index from {url}."),
        )
    };
    let client = crate::http_client::builder()
        .timeout(REQUEST_TIMEOUT)
        .build()
        .map_err(|_| unavailable())?;
    let response = client.get(&url).send().await.map_err(|error| {
        if error.is_timeout() {
            operation_error(
                "registry_unavailable",
                "Timed out fetching ACP Registry index.",
            )
        } else {
            unavailable()
        }
    })?;
    if !response.status().is_success() {
        // The `AcpRegistryError` cause as a Defect encodes it, with the HTTP failure inside.
        let mut error = unavailable();
        error["cause"] = json!({
            "cause": {
                "message": format!(
                    "StatusCode: non 2xx status code ({} GET {url})",
                    response.status().as_u16()
                ),
                "name": "HttpClientError",
            },
            "message": error["message"],
            "name": "AcpRegistryError",
        });
        return Err(error);
    }
    let bytes = response.bytes().await.map_err(|_| {
        operation_error(
            "registry_unavailable",
            "Could not read ACP Registry response body.",
        )
    })?;
    if bytes.len() > MAX_REGISTRY_BYTES {
        return Err(operation_error(
            "registry_unavailable",
            &format!("ACP Registry index exceeds {MAX_REGISTRY_BYTES} bytes."),
        ));
    }
    let text = String::from_utf8(bytes.to_vec()).map_err(|_| {
        operation_error(
            "registry_unavailable",
            "ACP Registry index is not valid UTF-8.",
        )
    })?;
    let index = decode_index(&text)?;
    let path = cache_path(cache_dir);
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
        let temporary = dir.join(format!(
            "registry.json.{}-{}.tmp",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        if std::fs::write(&temporary, &text).is_ok() {
            let _ = std::fs::rename(&temporary, &path);
        }
        let _ = std::fs::remove_file(&temporary);
    }
    Ok(index)
}

fn cached_index(cache_dir: &Path) -> Option<Value> {
    let text = std::fs::read_to_string(cache_path(cache_dir)).ok()?;
    decode_index(&text).ok()
}

/// `recentRegistry`: an index fetched within `max_age`, else a fresh fetch; when the network
/// fails, the index already loaded or the disk cache.
async fn recent_index(cache_dir: &Path, max_age: Option<Duration>) -> Result<Value, Value> {
    let mut state = state().lock().await;
    if let (Some(index), Some(at), Some(max_age)) = (&state.index, state.fetched_at, max_age)
        && at.elapsed() < max_age
    {
        return Ok(index.clone());
    }
    match fetch_index(cache_dir).await {
        Ok(index) => {
            state.index = Some(index.clone());
            state.fetched_at = Some(Instant::now());
            Ok(index)
        }
        Err(error) => {
            state.fetched_at = None;
            if let Some(index) = &state.index {
                return Ok(index.clone());
            }
            match cached_index(cache_dir) {
                Some(index) => {
                    state.index = Some(index.clone());
                    Ok(index)
                }
                None => Err(error),
            }
        }
    }
}

/// `refreshRegistry()` as `prepare` calls it: always a fresh fetch, falling back the same way.
pub(crate) async fn recent_index_for_prepare(cache_dir: &Path) -> Result<Value, Value> {
    recent_index(cache_dir, None).await
}

/// `loadRegistry`: the index already loaded, else the disk cache, else a fetch.
pub(super) async fn loaded_index(cache_dir: &Path) -> Result<Value, Value> {
    {
        let mut state = state().lock().await;
        if let Some(index) = &state.index {
            return Ok(index.clone());
        }
        if let Some(index) = cached_index(cache_dir) {
            state.index = Some(index.clone());
            return Ok(index);
        }
    }
    recent_index(cache_dir, None).await
}

/// `resolveAcpRegistryPlatformTarget`.
pub(crate) fn platform_target() -> Option<String> {
    let os = if cfg!(target_os = "macos") {
        "darwin"
    } else if cfg!(target_os = "linux") {
        "linux"
    } else if cfg!(target_os = "windows") {
        "windows"
    } else {
        return None;
    };
    let arch = if cfg!(target_arch = "aarch64") {
        "aarch64"
    } else if cfg!(target_arch = "x86_64") {
        "x86_64"
    } else {
        return None;
    };
    let libc = if os == "linux" && cfg!(target_env = "musl") {
        "-musl"
    } else {
        ""
    };
    Some(format!("{os}-{arch}{libc}"))
}

/// `resolveAcpRegistryDistribution` with the `auto` preference: the kind and its entry.
pub(crate) fn resolve_distribution(
    agent: &Value,
    target: Option<&str>,
) -> Option<(&'static str, Value)> {
    preferred_distribution(agent, target, "auto", false)
}

/// `resolveAcpRegistryDistribution`. An executable of the user's own (`overridden`) runs a glibc
/// build's arguments on musl too.
pub(super) fn preferred_distribution(
    agent: &Value,
    target: Option<&str>,
    preference: &str,
    overridden: bool,
) -> Option<(&'static str, Value)> {
    let candidates: Vec<&str> = match target {
        Some("windows-aarch64") => vec!["windows-aarch64", "windows-x86_64"],
        Some(target) => vec![target],
        None => Vec::new(),
    };
    let distribution = &agent["distribution"];
    let wanted = |kind: &str| preference == "auto" || preference == kind;
    let binary = candidates.iter().find_map(|target| {
        let binaries = &distribution["binary"];
        binaries.get(*target).or_else(|| {
            overridden
                .then(|| binaries.get(target.trim_end_matches("-musl")))
                .flatten()
        })
    });
    if let Some(binary) = binary.filter(|_| wanted("binary")) {
        return Some(("binary", binary.clone()));
    }
    for kind in ["npx", "uvx"].into_iter().filter(|kind| wanted(kind)) {
        if let Some(entry) = distribution.get(kind) {
            return Some((kind, entry.clone()));
        }
    }
    None
}

/// `searchRank`: lower ranks first, `None` excludes the agent.
fn search_rank(agent: &Value, query: &str) -> Option<u32> {
    let normalized = query.trim().to_lowercase();
    if normalized.is_empty() {
        return Some(100);
    }
    let id = agent["id"].as_str().unwrap_or_default().to_lowercase();
    let name = agent["name"].as_str().unwrap_or_default().to_lowercase();
    let authors = agent["authors"]
        .as_array()
        .map(|authors| {
            authors
                .iter()
                .filter_map(Value::as_str)
                .collect::<Vec<_>>()
                .join(" ")
        })
        .unwrap_or_default()
        .to_lowercase();
    let description = agent["description"]
        .as_str()
        .unwrap_or_default()
        .to_lowercase();
    let terms: Vec<&str> = normalized.split_whitespace().collect();
    if id == normalized || name == normalized {
        return Some(0);
    }
    if id.starts_with(&normalized) || name.starts_with(&normalized) {
        return Some(10);
    }
    let identity = format!("{id} {name}");
    let tokens: Vec<&str> = identity
        .split(|c: char| !(c.is_ascii_lowercase() || c.is_ascii_digit()))
        .filter(|t| !t.is_empty())
        .collect();
    if terms
        .iter()
        .all(|term| tokens.iter().any(|token| token.starts_with(term)))
    {
        return Some(20);
    }
    if terms
        .iter()
        .all(|term| id.contains(term) || name.contains(term))
    {
        return Some(30);
    }
    if terms.iter().all(|term| authors.contains(term)) {
        return Some(40);
    }
    let all = format!("{id} {name} {authors} {description}");
    if terms.iter().all(|term| all.contains(term)) {
        return Some(50);
    }
    None
}

/// `AcpRegistryCatalog.search`.
pub(crate) async fn search(cache_dir: &Path, input: &Value) -> Result<Value, Value> {
    let index = recent_index(cache_dir, Some(SEARCH_MAX_AGE)).await?;
    let query = input["query"].as_str().unwrap_or_default();
    let target = platform_target();
    let mut available: Vec<(&str, bool)> = Vec::new();
    let mut ranked = Vec::new();
    for agent in index["agents"].as_array().into_iter().flatten() {
        let Some((kind, entry)) = resolve_distribution(agent, target.as_deref()) else {
            continue;
        };
        let Some(rank) = search_rank(agent, query) else {
            continue;
        };
        let manager = match kind {
            "npx" => Some("npm"),
            "uvx" => Some("uv"),
            _ => None,
        };
        if let Some(manager) = manager {
            let found = match available.iter().find(|(m, _)| *m == manager) {
                Some((_, found)) => *found,
                None => {
                    let found = super::maintenance::resolve_command(manager, &Vec::new()).is_some();
                    available.push((manager, found));
                    found
                }
            };
            if !found {
                continue;
            }
        }
        ranked.push((rank, agent, kind, entry));
    }
    ranked.sort_by(|left, right| {
        let name = |a: &Value| a["name"].as_str().unwrap_or_default().to_lowercase();
        let id = |a: &Value| a["id"].as_str().unwrap_or_default().to_owned();
        left.0
            .cmp(&right.0)
            .then_with(|| name(left.1).cmp(&name(right.1)))
            .then_with(|| id(left.1).cmp(&id(right.1)))
    });
    let limit = input["limit"]
        .as_u64()
        .map_or(DEFAULT_SEARCH_LIMIT, |l| l as usize);
    let agents: Vec<Value> = ranked
        .into_iter()
        .take(limit)
        .map(|(_, agent, kind, entry)| {
            json!({
                "id": agent["id"],
                "name": agent["name"],
                "version": agent["version"],
                "description": agent["description"],
                "authors": agent.get("authors").cloned().unwrap_or_else(|| json!([])),
                "license": agent.get("license").cloned().unwrap_or(Value::Null),
                "website": agent.get("website").cloned().unwrap_or(Value::Null),
                "repository": agent.get("repository").cloned().unwrap_or(Value::Null),
                "icon": agent.get("icon").cloned().unwrap_or(Value::Null),
                "distribution": kind,
                "integrity": if kind == "binary" && entry.get("sha256").is_some() { "sha256" } else { "registry" },
            })
        })
        .collect();
    Ok(json!({"agents": agents}))
}

/// A platform directory a binary install unpacks into
/// (`^(darwin|linux|windows)-(aarch64|x86_64)(-musl)?$`).
fn platform_target_dir(name: &str) -> bool {
    let rest = ["darwin-", "linux-", "windows-"]
        .iter()
        .find_map(|os| name.strip_prefix(os));
    let Some(rest) = rest else { return false };
    let rest = ["aarch64", "x86_64"]
        .iter()
        .find_map(|arch| rest.strip_prefix(arch));
    matches!(rest, Some("" | "-musl"))
}

/// `AcpRegistryCatalog.uninstallManagedBinary`: removes an agent's downloaded binaries unless a
/// registry instance still launches that agent.
pub fn uninstall_managed_binary(
    base_dir: &Path,
    settings: &Map<String, Value>,
    input: &Value,
) -> Result<Value, Value> {
    let agent_id = input["agentId"]
        .as_str()
        .unwrap_or_default()
        .trim()
        .to_owned();
    if !matches_id(&agent_id) {
        return Err(operation_error(
            "install_failed",
            "ACP Registry managed binary uninstall received an invalid agent ID.",
        ));
    }
    let referenced = settings
        .get("providerInstances")
        .and_then(Value::as_object)
        .into_iter()
        .flat_map(|instances| instances.values())
        .any(|instance| {
            instance["driver"] == "acpRegistry"
                && instance["config"].is_object()
                && instance["config"]["source"] != "local"
                && instance["config"]["agentId"]
                    .as_str()
                    .is_some_and(|id| id.trim() == agent_id)
        });
    let kept = json!({"agentId": agent_id, "removed": false});
    let agent_root = base_dir.join("tools").join(&agent_id);
    if referenced || !agent_root.exists() {
        return Ok(kept);
    }
    let remove = || -> std::io::Result<bool> {
        let mut removed = false;
        for version in std::fs::read_dir(&agent_root)? {
            let version_root = version?.path();
            for entry in std::fs::read_dir(&version_root)? {
                let entry = entry?;
                if !platform_target_dir(&entry.file_name().to_string_lossy()) {
                    continue;
                }
                let path = entry.path();
                if path.is_dir() {
                    std::fs::remove_dir_all(&path)?;
                } else {
                    std::fs::remove_file(&path)?;
                }
                removed = true;
            }
            if std::fs::read_dir(&version_root)?.next().is_none() {
                std::fs::remove_dir_all(&version_root)?;
            }
        }
        if std::fs::read_dir(&agent_root)?.next().is_none() {
            std::fs::remove_dir_all(&agent_root)?;
        }
        Ok(removed)
    };
    match remove() {
        Ok(removed) => Ok(json!({"agentId": agent_id, "removed": removed})),
        Err(_) => Err(operation_error(
            "install_failed",
            &format!("Could not remove managed binaries for ACP Registry agent {agent_id}."),
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn package_specs() {
        assert!(npx_package("@scope/agent@1.2.3"));
        assert!(npx_package("agent@v1.2.3-beta.1"));
        assert!(!npx_package("agent@latest"));
        assert!(uvx_package("agent==1.0.0"));
        assert!(!uvx_package("agent"));
    }

    #[test]
    fn ranks() {
        let agent = json!({"id": "gemini-cli", "name": "Gemini CLI", "description": "Google", "authors": ["Google"]});
        assert_eq!(search_rank(&agent, "gemini"), Some(10));
        assert_eq!(search_rank(&agent, "cli"), Some(20));
        assert_eq!(search_rank(&agent, "google"), Some(40));
        assert_eq!(search_rank(&agent, "zzz"), None);
    }
}
