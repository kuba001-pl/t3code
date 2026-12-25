//! `UsageLimitSources`: usage limits read from places other than a provider's own sign-in, a
//! CLIProxyAPI hub or a server that answers with quota JSON. Read at startup, when the setting
//! changes, on request, and on the provider health interval while a client watches providers.
//!
//! Gap: a run stopped by a limit does not ask the hub when its accounts refill
//! (`UsageLimitResetFallback`).

pub(crate) mod cliproxy;
mod decode;
pub(super) mod readings;

use std::sync::LazyLock;
use std::time::Duration;

use regex::Regex;
use serde_json::{Map, Value, json};
use tokio::sync::{Mutex, watch};
use url::Url;

use self::cliproxy::Hub;
use self::decode::Decoded;
use crate::SharedState;
use crate::rpc::Reply;
use crate::settings_redaction::is_secret_reference;
use crate::workspace::wire::{die, fail, success};

const QUOTA_TIMEOUT: Duration = Duration::from_secs(10);
const QUOTA_MAX_BYTES: usize = 1024 * 1024;
/// How often to look again while the health interval is off.
const IDLE_WAIT: Duration = Duration::from_secs(60);

pub struct Sources {
    snapshots: watch::Sender<Vec<Value>>,
    /// Reads run one at a time, so a slow read of old settings cannot bring a source back.
    lock: Mutex<()>,
}

impl Default for Sources {
    fn default() -> Self {
        Self {
            snapshots: watch::Sender::new(Vec::new()),
            lock: Mutex::new(()),
        }
    }
}

impl Sources {
    pub fn current(&self) -> Vec<Value> {
        self.snapshots.borrow().clone()
    }

    /// The current sources at once, then each change.
    pub fn subscribe(&self) -> watch::Receiver<Vec<Value>> {
        let mut changes = self.snapshots.subscribe();
        changes.mark_changed();
        changes
    }

    fn publish(&self, next: Vec<Value>) {
        self.snapshots.send_if_modified(|current| {
            let changed = *current != next;
            if changed {
                *current = next;
            }
            changed
        });
    }
}

struct Config {
    http: bool,
    label: Option<String>,
    url: String,
    key: Value,
}

impl Config {
    fn of(settings: &Map<String, Value>, id: &str) -> Option<Self> {
        let entry = settings.get("usageLimitSources")?.get(id)?;
        if entry["enabled"] == json!(false) {
            return None;
        }
        Some(Self {
            http: entry["kind"] == "http",
            label: entry["label"].as_str().map(str::to_owned),
            url: entry["url"].as_str().unwrap_or_default().to_owned(),
            key: entry
                .get("managementKey")
                .cloned()
                .unwrap_or_else(|| json!("")),
        })
    }

    async fn management_key(&self, settings: &Map<String, Value>) -> String {
        match self.key.as_str() {
            Some(key) => key.to_owned(),
            None => super::checks::read_secret_reference(settings, &self.key)
                .await
                .unwrap_or_default(),
        }
    }

    fn missing_key(&self) -> &'static str {
        if self.key.is_string() {
            "No management key configured."
        } else {
            "Could not read the management key from its secret provider."
        }
    }

    fn source_label(&self, id: &str) -> String {
        let host = || {
            let url = Url::parse(&self.url).ok()?;
            let host = url.host_str()?;
            Some(match url.port() {
                Some(port) => format!("{host}:{port}"),
                None => host.to_owned(),
            })
        };
        let named = |text: String| (!text.is_empty()).then_some(text);
        self.label
            .clone()
            .and_then(named)
            .or_else(|| host().and_then(named))
            .or_else(|| named(id.trim().to_owned()))
            .unwrap_or_else(|| "Usage limit source".to_owned())
    }
}

/// `readSource`.
async fn read_source(settings: &Map<String, Value>, id: &str, config: &Config) -> Value {
    let checked_at = crate::time::now_iso();
    let url = Url::parse(&config.url)
        .ok()
        .filter(|url| matches!(url.scheme(), "http" | "https"));
    let mut out = json!({
        "id": id,
        "kind": if config.http { "http" } else { "cliproxy" },
        "label": config.source_label(id),
    });
    if let Some(url) = &url {
        let origin = url.origin().ascii_serialization();
        if !config.http {
            out["origin"] = json!(origin);
            out["endpoint"] = json!(format!("{origin}{}", cliproxy::base_path(url.path())));
        } else if url.query().is_none_or(str::is_empty) && config.key == "" {
            // A token or query can scope the data, and neither may reach clients: only a bare,
            // anonymous URL names a source that environments share.
            out["endpoint"] = json!(format!("{origin}{}", url.path()));
        }
    }
    out["checkedAt"] = json!(checked_at);
    out["accounts"] = json!([]);
    let key = config.management_key(settings).await;
    if config.http {
        let Some(url) = url.filter(|url| url.username().is_empty() && url.password().is_none())
        else {
            out["error"] = json!("Invalid HTTP quota source URL.");
            return out;
        };
        if !config.key.is_string() && key.is_empty() {
            out["error"] = json!("Could not resolve the quota source token.");
            return out;
        }
        let mut url = url;
        if url.query() == Some("") {
            url.set_query(None);
        }
        match tokio::time::timeout(QUOTA_TIMEOUT, read_quota(url, &key)).await {
            Ok(Ok(accounts)) => out["quotaAccounts"] = accounts,
            _ => out["error"] = json!("Could not read the HTTP quota source."),
        }
        return out;
    }
    if key.is_empty() {
        out["error"] = json!(config.missing_key());
        return out;
    }
    let hub = Hub {
        url: &config.url,
        management_key: &key,
    };
    match hub.read_accounts().await {
        Ok((accounts, unread)) => {
            out["accounts"] = json!(accounts);
            if !unread.is_empty() {
                out["unreadProviders"] = json!(unread);
            }
        }
        Err(detail) => out["error"] = json!(detail),
    }
    out
}

/// `HttpQuotaResponse` from a quota server, at most 1 MiB and without redirects.
async fn read_quota(url: Url, key: &str) -> Decoded<Value> {
    let mut request = cliproxy::http_client()
        .get(url)
        .header("accept", "application/json");
    if !key.is_empty() {
        request = request.header("authorization", format!("Bearer {key}"));
    }
    let mut response = request.send().await.map_err(|_| ())?;
    if !response.status().is_success() {
        return Err(());
    }
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|_| ())? {
        body.extend_from_slice(&chunk);
        if body.len() > QUOTA_MAX_BYTES {
            return Err(());
        }
    }
    decode_quota(&String::from_utf8_lossy(&body))
}

fn decode_quota(text: &str) -> Decoded<Value> {
    let answer = decode::parse(text)?;
    decode::object(&answer)?;
    if answer["version"].as_f64() != Some(1.0) {
        return Err(());
    }
    let mut accounts = Vec::new();
    for account in decode::required(&answer, "accounts")?
        .as_array()
        .ok_or(())?
    {
        decode::object(account)?;
        let mut out = json!({
            "id": decode::trimmed(&account["id"])?,
            "label": decode::trimmed(&account["label"])?,
        });
        if let Some(instance) = account.get("providerInstanceId") {
            let instance = decode::trimmed(instance)?;
            let slug = instance.len() <= 64
                && instance.starts_with(|c: char| c.is_ascii_alphabetic())
                && instance
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-'));
            if !slug {
                return Err(());
            }
            out["providerInstanceId"] = json!(instance);
        }
        let mut windows = Vec::new();
        for window in decode::required(account, "windows")?.as_array().ok_or(())? {
            decode::object(window)?;
            let kind = decode::string(&window["kind"])?;
            let used = decode::number(&window["usedPercent"])?;
            if !matches!(kind, "session" | "weekly" | "monthly" | "other")
                || !(0.0..=100.0).contains(&used)
            {
                return Err(());
            }
            let mut row = json!({
                "id": decode::trimmed(&window["id"])?,
                "kind": kind,
                "label": decode::trimmed(&window["label"])?,
                "usedPercent": readings::js_number(used),
            });
            if let Some(at) = decode::optional_str(window, "resetsAt")? {
                row["resetsAt"] = json!(at);
            }
            windows.push(row);
        }
        out["windows"] = json!(windows);
        accounts.push(out);
    }
    Ok(json!(accounts))
}

/// `keepLastGoodReadings`: a refused read of one account keeps its last good reading. Hubs reuse
/// auth file names, so only the same hub and the same listed login may lend one.
fn keep_last_good(previous: &[Value], next: Vec<Value>) -> Vec<Value> {
    let failed = |account: &Value| account["usageLimits"]["unavailable"]["reason"] == "probeFailed";
    let keep = |before: &Value, account: &Value| -> Option<Value> {
        if !failed(account) || (account["email"].is_null() && account["workspaceId"].is_null()) {
            return None;
        }
        let last = before["accounts"].as_array()?.iter().find(|candidate| {
            ["id", "driver", "email", "workspaceId"]
                .iter()
                .all(|key| candidate[*key] == account[*key])
        })?;
        if !last["usageLimits"]["unavailable"].is_null() {
            return None;
        }
        // Only the reading is lent; a model list that was not read stays unknown.
        let mut kept = last.clone();
        let fields = kept.as_object_mut()?;
        fields.insert(
            "models".into(),
            account.get("models").cloned().unwrap_or_default(),
        );
        Some(kept)
    };
    next.into_iter()
        .map(|mut source| {
            let Some(before) = previous.iter().find(|candidate| {
                candidate["id"] == source["id"] && candidate["endpoint"] == source["endpoint"]
            }) else {
                return source;
            };
            for account in source["accounts"].as_array_mut().into_iter().flatten() {
                if let Some(kept) = keep(before, account) {
                    *account = kept;
                }
            }
            source
        })
        .collect()
}

/// Reads every enabled source again.
pub async fn refresh(state: &SharedState) {
    let sources = &state.host.usage_sources;
    let _guard = sources.lock.lock().await;
    let settings = state.host.settings.get_hydrated();
    let enabled: Vec<(String, Config)> = settings
        .get("usageLimitSources")
        .and_then(Value::as_object)
        .into_iter()
        .flat_map(Map::keys)
        .filter_map(|id| Some((id.clone(), Config::of(&settings, id)?)))
        .collect();
    let read = futures_util::future::join_all(
        enabled
            .iter()
            .map(|(id, config)| read_source(&settings, id, config)),
    )
    .await;
    let next = keep_last_good(&sources.current(), read);
    sources.publish(next);
}

/// The settings a change of which reads the sources again.
fn watched(settings: &Map<String, Value>) -> Value {
    let sources = settings.get("usageLimitSources").cloned();
    let by_reference = sources
        .as_ref()
        .and_then(Value::as_object)
        .is_some_and(|sources| {
            sources.values().any(|source| {
                source["enabled"] != json!(false) && is_secret_reference(&source["managementKey"])
            })
        });
    let mut out = json!({"sources": sources});
    if by_reference {
        out["secretProviders"] = settings.get("secretProviders").cloned().unwrap_or_default();
    }
    out
}

pub fn start(state: &SharedState) {
    let mut changes = state.host.settings.subscribe();
    let mut last = watched(&state.host.settings.get_hydrated());
    let watcher = state.clone();
    tokio::spawn(async move {
        refresh(&watcher).await;
        loop {
            match changes.recv().await {
                Ok(_) | Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                    let next = watched(&watcher.host.settings.get_hydrated());
                    if next != last {
                        last = next;
                        refresh(&watcher).await;
                    }
                }
                Err(tokio::sync::broadcast::error::RecvError::Closed) => return,
            }
        }
    });
    let state = state.clone();
    tokio::spawn(async move {
        let interval =
            || super::settings_patch::provider_health_interval(&state.host.settings.get());
        loop {
            tokio::time::sleep(interval().unwrap_or(IDLE_WAIT)).await;
            if interval().is_some()
                && super::background::get().should_run_scope_work(
                    &json!({"type": "provider-status"}),
                    &state.host.settings.get(),
                )
            {
                refresh(&state).await;
            }
        }
    });
}

fn source_error(detail: &str) -> Reply {
    fail(json!({"_tag": "UsageLimitSourceError", "detail": detail}))
}

/// `provider.consumeResetCredit`: redeems a reset an instance's own account or a hub's Codex
/// account has banked.
pub async fn consume_reset_credit(state: &SharedState, payload: &Value) -> Reply {
    let setup_error = |instance: &str, detail: &str| {
        fail(json!({
            "_tag": "ProviderSetupError",
            "instanceId": instance,
            "operation": "consume-reset-credit",
            "detail": detail,
        }))
    };
    // Both forms of the input are tried, and each names its first problem.
    static SLUG: LazyLock<Regex> =
        LazyLock::new(|| Regex::new("^[a-zA-Z][a-zA-Z0-9_-]*$").expect("slug"));
    let text = |key: &str, slug: bool| -> Result<&str, String> {
        let problem = match payload.get(key) {
            None => "Missing key",
            Some(Value::String(text)) if text.trim().is_empty() => "Expected a non-blank string",
            Some(Value::String(text)) if slug && text.trim().len() > 64 => {
                "Expected a value with a length of at most 64"
            }
            Some(Value::String(text)) if slug && !SLUG.is_match(text.trim()) => {
                "Expected a string matching the RegExp ^[a-zA-Z][a-zA-Z0-9_-]*$"
            }
            Some(Value::String(text)) => return Ok(text.trim()),
            Some(_) => "Expected string",
        };
        Err(format!("{problem}\n  at [\"{key}\"]"))
    };
    let direct = text("instanceId", true).and_then(|instance| {
        // Optional, and null counts as left out.
        if payload
            .get("creditId")
            .is_some_and(|credit| !credit.is_null())
        {
            text("creditId", false)
                .map_err(|why| why.replace("Expected string\n", "Expected string | null\n"))?;
        }
        Ok(instance)
    });
    let source_id = || match payload.get("sourceId") {
        Some(Value::String(id)) => Ok(id.as_str()),
        None => Err("Missing key\n  at [\"sourceId\"]".to_owned()),
        Some(_) => Err("Expected string\n  at [\"sourceId\"]".to_owned()),
    };
    let hub_form = || {
        Ok::<_, String>((
            source_id()?,
            text("accountId", false)?,
            text("creditId", false)?,
        ))
    };
    let not_direct = match direct {
        Err(problem) => problem,
        Ok(instance) => {
            let settings = state.host.settings.get();
            let providers =
                crate::server_config::read_providers(&state.config.caches_dir(), &settings);
            let Some(provider) = providers.iter().find(|p| p["instanceId"] == instance) else {
                return setup_error(instance, "Provider instance not found.");
            };
            if provider["enabled"] == json!(false) {
                return setup_error(instance, "This provider is disabled.");
            }
            let status = &state.orchestrator.providers.status;
            let credit = payload["creditId"].as_str().map(str::trim);
            return match crate::provider::reset_credits::redeem(status, instance, credit).await {
                Some(Ok(outcome)) => success(json!({"outcome": outcome})),
                Some(Err(detail)) => setup_error(instance, &detail),
                None => setup_error(instance, "This provider does not bank reset credits."),
            };
        }
    };
    let (source, account, credit) = match hub_form() {
        Ok(input) => input,
        Err(problem) => return die(format!("{not_direct}\n{problem}")),
    };
    let sources = &state.host.usage_sources;
    let _guard = sources.lock.lock().await;
    let settings = state.host.settings.get_hydrated();
    let Some(config) = Config::of(&settings, source).filter(|config| !config.http) else {
        return source_error("The usage limit source is missing or disabled.");
    };
    let key = config.management_key(&settings).await;
    if key.is_empty() {
        return source_error(config.missing_key());
    }
    let hub = Hub {
        url: &config.url,
        management_key: &key,
    };
    let result = match hub.consume(account, credit).await {
        Ok(result) => result,
        Err(detail) => return source_error(&detail),
    };
    // The reading changed, so a refused read must not bring back the one from before.
    let read = read_source(&settings, source, &config).await;
    let next = sources
        .current()
        .into_iter()
        .map(|current| {
            if current["id"] == source {
                read.clone()
            } else {
                current
            }
        })
        .collect();
    sources.publish(next);
    success(result)
}

/// `UsageLimitSourceSnapshots` as sent: texts trimmed, and a source that does not fit the
/// contract left out (`ForwardCompatibleArray`).
pub fn on_wire(sources: &[Value]) -> Vec<Value> {
    fn trim(value: Option<&mut Value>) -> Option<()> {
        if let Some(Value::String(text)) = value {
            if text.trim().is_empty() {
                return None;
            }
            *text = text.trim().to_owned();
        }
        Some(())
    }
    let fit = |source: &Value| -> Option<Value> {
        let mut source = source.clone();
        for account in source["accounts"].as_array_mut().into_iter().flatten() {
            for key in ["id", "email", "workspaceId"] {
                trim(account.get_mut(key))?;
            }
            let limits = &mut account["usageLimits"];
            trim(limits.pointer_mut("/resetCredits/nextCreditId"))?;
            let whole = |window: &Value| {
                window
                    .get("windowDurationMins")
                    .is_none_or(|minutes| minutes.as_u64().is_some())
            };
            if !limits["windows"].as_array()?.iter().all(whole) {
                return None;
            }
        }
        Some(source)
    };
    sources.iter().filter_map(fit).collect()
}

/// `usageLimitSourceCheckStamps`, when nothing but the check times differ.
pub fn check_stamps(previous: &[Value], next: &[Value]) -> Option<Vec<Value>> {
    fn without_times(value: &Value) -> Value {
        match value {
            Value::Object(fields) => fields
                .iter()
                .filter(|(key, _)| *key != "checkedAt")
                .map(|(key, value)| (key.clone(), without_times(value)))
                .collect::<Map<_, _>>()
                .into(),
            Value::Array(items) => items.iter().map(without_times).collect(),
            other => other.clone(),
        }
    }
    if previous.len() != next.len()
        || !previous
            .iter()
            .zip(next)
            .all(|(a, b)| without_times(a) == without_times(b))
    {
        return None;
    }
    let mut stamps = Vec::new();
    for (before, after) in previous.iter().zip(next) {
        let accounts = |source: &Value| source["accounts"].as_array().cloned().unwrap_or_default();
        let changed: Vec<Value> = accounts(before)
            .iter()
            .zip(&accounts(after))
            .enumerate()
            .filter(|(_, (a, b))| {
                a["usageLimits"]["checkedAt"] != b["usageLimits"]["checkedAt"]
                    && b["id"].as_str().is_some_and(|id| !id.trim().is_empty())
            })
            .map(|(index, (_, b))| {
                json!({"index": index, "id": b["id"], "checkedAt": b["usageLimits"]["checkedAt"]})
            })
            .collect();
        let mut stamp = json!({"id": after["id"]});
        if before["checkedAt"] != after["checkedAt"] {
            stamp["checkedAt"] = after["checkedAt"].clone();
        }
        if !changed.is_empty() {
            stamp["accounts"] = json!(changed);
        }
        if stamp.as_object().is_some_and(|stamp| stamp.len() > 1) {
            stamps.push(stamp);
        }
    }
    Some(stamps)
}

/// `withUsageLimitsCommands`: `/usage-limits` for each provider something here reports limits
/// of. A hub that could not be read may route to any of them.
pub fn with_commands(providers: &mut [Value], sources: &[Value]) {
    let command =
        json!({"name": "usage-limits", "description": "Show this provider's usage limits"});
    let unreadable = sources.iter().any(|source| {
        source["kind"] == "cliproxy"
            && !source["error"].is_null()
            && source["accounts"].as_array().is_some_and(Vec::is_empty)
    });
    let accounts = sources
        .iter()
        .flat_map(|source| source["accounts"].as_array().into_iter().flatten());
    let reporting = providers.iter().filter(|provider| {
        provider["enabled"] == json!(true)
            && provider["installed"] == json!(true)
            && provider["availability"] != "unavailable"
            && !provider["usageLimits"].is_null()
    });
    let drivers: Vec<Value> = reporting
        .chain(accounts)
        .map(|entry| entry["driver"].clone())
        .collect();
    let add = |catalog: &mut Value| {
        if let Some(commands) = catalog["slashCommands"].as_array_mut() {
            commands.retain(|existing| existing["name"] != command["name"]);
            commands.push(command.clone());
        }
    };
    for provider in providers
        .iter_mut()
        .filter(|provider| unreadable || drivers.contains(&provider["driver"]))
    {
        add(provider);
        for snapshot in provider
            .get_mut("workspaceSnapshots")
            .and_then(Value::as_array_mut)
            .into_iter()
            .flatten()
        {
            add(snapshot);
        }
    }
}
