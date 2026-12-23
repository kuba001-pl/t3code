//! OpenCode's usage limits: what a 2.x server reports for its Console workspace
//! (`readServerUsageLimits`), and OpenCode Go's usage for the key OpenCode saved
//! (`readOpenCodeGoUsageLimits`), which is read only once the user allowed it (`usageAccess`).

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{LazyLock, Mutex};
use std::time::Duration;

use rusqlite::{Connection, OpenFlags, OptionalExtension};
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use super::lock;
use super::opencode_server::{Conn, Launch, location};
use crate::orchestration::{locale_compare, str_field};
use crate::time::{format_iso, now_iso, parse_iso};

const GO_USAGE_URL: &str = "https://opencode.ai/zen/go/v1/usage";
const CONSOLE_URL: &str = "https://opencode.ai/console";
const READ_TIMEOUT: Duration = Duration::from_secs(5);
const WORKSPACE_FAILED: &str = "OpenCode could not read workspace usage.";
const GO_FAILED: &str = "OpenCode Go could not read usage.";
/// The id, kind, label and length of OpenCode Go's windows.
const GO_WINDOWS: [(&str, &str, &str, Option<i64>); 3] = [
    ("rolling", "session", "Session", Some(300)),
    ("weekly", "weekly", "Weekly", Some(10_080)),
    ("monthly", "monthly", "Monthly", None),
];

/// The version of each instance's server that has no limits route (`unsupportedUsageVersion`).
static WITHOUT_ROUTE: LazyLock<Mutex<HashMap<String, String>>> = LazyLock::new(Mutex::default);

fn unavailable(reason: &str, message: Option<&str>) -> Value {
    let mut limits =
        json!({"checkedAt": now_iso(), "windows": [], "unavailable": {"reason": reason}});
    if let Some(message) = message {
        limits["unavailable"]["message"] = json!(message);
    }
    limits
}

fn is_unsupported(limits: &Value) -> bool {
    limits["unavailable"]["reason"] == "unsupported"
}

pub(super) fn workspace_failed() -> Value {
    unavailable("probeFailed", Some(WORKSPACE_FAILED))
}

/// `checkUsageLimits` for a 2.x server.
pub(super) async fn of_server(
    instance_id: &str,
    instance: &Value,
    launch: &Launch,
    version: &str,
    conn: &Conn,
    directory: Option<&str>,
) -> Value {
    let known = lock(&WITHOUT_ROUTE).get(instance_id).map(String::as_str) == Some(version);
    let reported = if known {
        None
    } else {
        tokio::time::timeout(READ_TIMEOUT, server_limits(conn, directory))
            .await
            .unwrap_or_else(|_| Some(workspace_failed()))
    };
    let Some(limits) = reported else {
        lock(&WITHOUT_ROUTE).insert(instance_id.to_owned(), version.to_owned());
        return of_saved_key(instance, launch).await;
    };
    if !is_unsupported(&limits) {
        return limits;
    }
    // Without a Console workspace the server reports nothing, but a local Go key has usage.
    let saved = of_saved_key(instance, launch).await;
    if is_unsupported(&saved) {
        limits
    } else {
        saved
    }
}

#[derive(Deserialize)]
struct Meter {
    percent: f64,
    limited: bool,
    #[serde(rename = "resetsAt")]
    resets_at: f64,
}

#[derive(Deserialize)]
struct Go {
    rolling: Meter,
    weekly: Meter,
    monthly: Meter,
}

#[derive(Deserialize)]
struct BudgetModel {
    #[serde(rename = "providerID")]
    provider_id: String,
    #[serde(rename = "modelID")]
    model_id: String,
    name: String,
    spent: Option<f64>,
}

#[derive(Deserialize)]
struct Budget {
    id: String,
    limit: f64,
    spent: f64,
    scope: String,
    per: String,
    coverage: String,
    models: Vec<BudgetModel>,
    shared: bool,
    #[serde(rename = "resetsAt")]
    resets_at: f64,
}

#[derive(Deserialize)]
struct Workspace {
    id: String,
    name: Option<String>,
    #[serde(rename = "usageURL")]
    usage_url: String,
}

#[derive(Deserialize)]
struct Report {
    workspace: Workspace,
    go: Option<Go>,
    budgets: Vec<Budget>,
}

fn budget_percent(spent: f64, limit: f64) -> f64 {
    if limit <= 0.0 {
        100.0
    } else {
        (spent / limit * 100.0).clamp(0.0, 100.0)
    }
}

fn number(value: f64) -> Value {
    if value.fract() == 0.0 {
        json!(value as i64)
    } else {
        json!(value)
    }
}

/// `None` when the server has no such route, which leaves the saved key's usage.
async fn server_limits(conn: &Conn, directory: Option<&str>) -> Option<Value> {
    let query: Vec<(&str, &str)> = directory.map(location).into_iter().flatten().collect();
    let body = match conn.get("/api/experimental/usage/limits", &query).await {
        Ok(body) => body,
        Err(error) if matches!(error.status, 404 | 405) => return None,
        Err(error) => {
            let named = str_field(&error.body, "message").map(str::trim);
            return Some(unavailable(
                "probeFailed",
                named
                    .filter(|message| !message.is_empty())
                    .or(Some(WORKSPACE_FAILED)),
            ));
        }
    };
    // An older server answers unknown routes with its web page.
    if body.is_null() {
        return None;
    }
    if body.get("data") == Some(&Value::Null) {
        return Some(unavailable("unsupported", None));
    }
    let Ok(report) = serde_json::from_value::<Report>(body["data"].clone()) else {
        return Some(workspace_failed());
    };
    let external = url::Url::parse(&report.workspace.usage_url)
        .ok()
        .filter(|url| matches!(url.scheme(), "http" | "https"))
        .map(|url| {
            let name = report.workspace.name.as_deref().map(str::trim);
            let label = name.filter(|name| !name.is_empty());
            json!({"label": label.unwrap_or(&report.workspace.id), "url": url.as_str()})
        });
    let mut limits = if report.go.is_none() && report.budgets.is_empty() {
        unavailable("unsupported", None)
    } else {
        let covers_all = |budget: &Budget| budget.coverage == "all" && budget.per == "set";
        let providers = if report.budgets.iter().any(covers_all) {
            console_providers(conn, &query).await
        } else {
            Vec::new()
        };
        let mut windows = report.go.map(|go| go_windows(&go)).unwrap_or_default();
        for budget in &report.budgets {
            windows.extend(budget_windows(budget, &providers));
        }
        sort_windows(&mut windows);
        json!({"checkedAt": now_iso(), "windows": windows,
            "credentialFingerprint": format!("workspace:{}", report.workspace.id)})
    };
    if let Some(external) = external {
        limits["externalUsage"] = external;
    }
    Some(limits)
}

async fn console_providers(conn: &Conn, query: &[(&str, &str)]) -> Vec<String> {
    let listed = conn.get("/api/provider", query).await.unwrap_or_default();
    let providers = listed["data"].as_array().into_iter().flatten();
    providers
        .filter(|provider| {
            provider["integrationID"] == "opencode" && provider["id"] != "opencode-go"
        })
        .filter_map(|provider| str_field(provider, "id").map(str::to_owned))
        .collect()
}

fn go_windows(go: &Go) -> Vec<Value> {
    GO_WINDOWS
        .iter()
        .zip([&go.rolling, &go.weekly, &go.monthly])
        .map(|(&(key, kind, label, minutes), meter)| {
            let used = if meter.limited {
                100.0
            } else {
                meter.percent.clamp(0.0, 100.0)
            };
            go_window(
                key,
                kind,
                label,
                minutes,
                used,
                &format_iso(meter.resets_at as i64),
            )
        })
        .collect()
}

fn go_window(
    key: &str,
    kind: &str,
    label: &str,
    minutes: Option<i64>,
    used: f64,
    resets_at: &str,
) -> Value {
    let mut window = json!({"id": format!("go_{key}"), "kind": kind, "label": format!("Go · {label}"),
        "usedPercent": number(used), "resetsAt": resets_at});
    if let Some(minutes) = minutes {
        window["windowDurationMins"] = json!(minutes);
    }
    window
}

fn budget_windows(budget: &Budget, providers: &[String]) -> Vec<Value> {
    let scope = if budget.shared || budget.scope == "combined" {
        "Shared"
    } else {
        "Individual"
    };
    let resets_at = format_iso(budget.resets_at as i64);
    let slug = |model: &BudgetModel| format!("{}/{}", model.provider_id, model.model_id);
    let per_model = budget.per == "model";
    if per_model
        && budget.coverage == "models"
        && !budget.models.is_empty()
        && budget.models.iter().all(|model| model.spent.is_some())
    {
        return budget
            .models
            .iter()
            .map(|model| {
                json!({
                    "id": format!("budget_{}_{}_{}", budget.id, model.provider_id, model.model_id),
                    "kind": "other",
                    "label": format!("Console · {scope} · {}", model.name),
                    "modelIds": [slug(model)],
                    "usedPercent": number(budget_percent(model.spent.unwrap_or(budget.spent), budget.limit)),
                    "resetsAt": resets_at,
                })
            })
            .collect();
    }
    let names: Vec<&str> = budget
        .models
        .iter()
        .map(|model| model.name.as_str())
        .collect();
    let covered = match names.join(", ") {
        _ if budget.coverage == "all" => "All spend".to_owned(),
        names if names.is_empty() => "Models".to_owned(),
        names => names,
    };
    let most_used = if per_model { " · Most used model" } else { "" };
    let mut window = json!({
        "id": format!("budget_{}", budget.id),
        "kind": "other",
        "label": format!("Console · {scope} · {covered}{most_used}"),
        "usedPercent": number(budget_percent(budget.spent, budget.limit)),
        "resetsAt": resets_at,
    });
    // Spend summed over the models cannot say which of them is used up.
    if per_model {
        window["modelIds"] = json!([]);
    } else if budget.coverage == "models" {
        window["modelIds"] = budget.models.iter().map(slug).collect();
    } else {
        window["providerIds"] = json!(providers);
    }
    vec![window]
}

/// `sortWindows`.
fn sort_windows(windows: &mut [Value]) {
    let rank = |window: &Value| match window["kind"].as_str() {
        Some("session") => 0,
        Some("weekly") => 1,
        Some("monthly") => 2,
        _ => 3,
    };
    let id = |window: &Value| str_field(window, "id").unwrap_or_default().to_owned();
    windows.sort_by(|a, b| {
        rank(a)
            .cmp(&rank(b))
            .then_with(|| locale_compare(&id(a), &id(b)))
    });
}

/// OpenCode Go's usage for the key OpenCode saved on this machine. A server the user runs owns
/// its credentials, so the local account is never read for it.
pub(super) async fn of_saved_key(instance: &Value, launch: &Launch) -> Value {
    if instance["usageAccess"] != "allowed" {
        return json!({"checkedAt": now_iso(), "windows": [], "needsUsageAccess": true});
    }
    if !launch.server_url.is_empty() {
        return unavailable("unsupported", None);
    }
    let read = async {
        let keys = saved_keys(launch).await?;
        go_limits(&keys).await
    };
    tokio::time::timeout(READ_TIMEOUT, read)
        .await
        .ok()
        .flatten()
        .unwrap_or_else(|| unavailable("probeFailed", Some(GO_FAILED)))
}

/// The keys to try, in the order OpenCode prefers them; `None` when its sign-in file is unreadable.
async fn saved_keys(launch: &Launch) -> Option<Vec<String>> {
    let env = |name: &str| {
        let set = launch.env.iter().rev().find(|(key, _)| key == name);
        set.map(|(_, value)| value.clone())
            .or_else(|| std::env::var(name).ok())
    };
    let given = |name: &str| env(name).filter(|value| !value.is_empty());
    let data = given("XDG_DATA_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(given("HOME").unwrap_or_default()).join(".local/share"));
    let inline = given("OPENCODE_AUTH_CONTENT");
    let auth = match &inline {
        Some(content) => content.clone(),
        None => match tokio::fs::read_to_string(data.join("opencode/auth.json")).await {
            Ok(content) => content,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => "{}".to_owned(),
            Err(_) => return None,
        },
    };
    let auth = serde_json::from_str::<Value>(&auth)
        .ok()
        .filter(Value::is_object)?;
    let go = &auth["opencode-go"];
    let go_key = str_field(go, "key")
        .filter(|_| go["type"] == "api")
        .map(str::to_owned)
        .or_else(|| env("OPENCODE_API_KEY"));
    let database = env("OPENCODE_DB").unwrap_or_else(|| "opencode.db".to_owned());
    let mut keys = Vec::new();
    // OpenCode 2 imports auth.json once, so a key replaced since is only in its database.
    if inline.is_none() && database != ":memory:" {
        let path = data.join("opencode").join(database);
        let stored = tokio::task::spawn_blocking(move || {
            ["opencode", "opencode-go"].map(|integration| stored_key(&path, integration))
        });
        keys.extend(stored.await.ok()?.into_iter().flatten());
    }
    keys.extend(go_key.map(|key| key.trim().to_owned()));
    keys.retain(|key| !key.is_empty());
    let mut seen = std::collections::HashSet::new();
    keys.retain(|key| seen.insert(key.clone()));
    Some(keys)
}

/// `readStoredApiKey`: only the active connection counts, so another account never stands in.
fn stored_key(database: &std::path::Path, integration: &str) -> Option<String> {
    let connection =
        Connection::open_with_flags(database, OpenFlags::SQLITE_OPEN_READ_ONLY).ok()?;
    connection.busy_timeout(Duration::from_millis(100)).ok()?;
    let value: String = connection
        .query_row(
            "SELECT value FROM credential
             WHERE integration_id = ? AND active IS NOT 0
             ORDER BY active DESC, time_created DESC, id DESC LIMIT 1",
            [integration],
            |row| row.get(0),
        )
        .optional()
        .ok()??;
    let stored: Value = serde_json::from_str(&value).ok()?;
    if let Some(server) = str_field(&stored["metadata"], "server") {
        let url = url::Url::parse(server).ok()?;
        let server = format!("{}{}", url.origin().ascii_serialization(), url.path());
        if server.trim_end_matches('/') != CONSOLE_URL {
            return None;
        }
    }
    str_field(&stored, "key")
        .filter(|_| stored["type"] == "key")
        .map(|key| key.trim().to_owned())
}

/// `None` for an answer that is not a usage report.
async fn go_limits(keys: &[String]) -> Option<Value> {
    if keys.is_empty() {
        return Some(unavailable("unsupported", None));
    }
    let client = crate::http_client::builder().build().ok()?;
    let mut answer = None;
    for key in keys {
        let response = client
            .get(GO_USAGE_URL)
            .bearer_auth(key)
            .send()
            .await
            .ok()?;
        let refused = matches!(response.status().as_u16(), 401 | 403);
        answer = Some((key, response));
        if !refused {
            break;
        }
    }
    let (key, response) = answer?;
    // A valid Zen key can exist without a Go subscription.
    if response.status().as_u16() == 403 {
        return Some(unavailable("unsupported", None));
    }
    let body: Value = response.error_for_status().ok()?.json().await.ok()?;
    let windows = GO_WINDOWS
        .iter()
        .map(|&(name, kind, label, minutes)| {
            let window = &body["usage"][name];
            let resets_at = format_iso(parse_iso(window["resetsAt"].as_str()?)?);
            let used = window["percent"].as_f64()?.clamp(0.0, 100.0);
            Some(go_window(name, kind, label, minutes, used, &resets_at))
        })
        .collect::<Option<Vec<_>>>()?;
    // Unkeyed, so environments that share the key are recognised.
    let digest = Sha256::digest(format!("opencode-go\0{key}").as_bytes());
    let fingerprint: String = digest.iter().map(|byte| format!("{byte:02x}")).collect();
    Some(json!({"checkedAt": now_iso(), "windows": windows, "credentialFingerprint": fingerprint}))
}
