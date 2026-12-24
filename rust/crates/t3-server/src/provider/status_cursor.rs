//! Grok Build's status probe (`packages/provider-cursor/src/server/status.ts`,
//! `CursorSdkCatalog.ts`, `usageLimits.ts`): the account and model catalog from Cursor's public
//! HTTP routes, so a signed-in startup never starts the SDK, then the plan's usage windows.

use std::time::Duration;

use std::path::Path;

use serde_json::{Value, json};

use super::cursor::instance_env_value;
use crate::orchestration::str_field;
use crate::time::{format_iso, now_iso};

/// `CURSOR_SDK_VERSION`: the `@cursor/sdk` T3's worker bundles.
const SDK_VERSION: &str = "1.5.5";
const CATALOG_TIMEOUT_MS: u64 = 15_000;
const DEFAULT_API_ENDPOINT: &str = "https://api2.cursor.sh";
const USAGE_TIMEOUT: Duration = Duration::from_secs(10);
/// `CURSOR_USAGE_WINDOWS`.
const USAGE_WINDOWS: [(&str, &str); 3] = [
    ("totalPercentUsed", "Overall"),
    ("autoPercentUsed", "Cursor Models"),
    ("apiPercentUsed", "Other Models"),
];

/// `CursorSdkCatalogError`.
struct CatalogError {
    status: Option<u16>,
    code: Option<String>,
}

impl CatalogError {
    fn authentication(&self) -> bool {
        self.status == Some(401)
    }
    fn plan_required(&self) -> bool {
        self.code.as_deref() == Some("plan_required")
    }
    fn account_blocked(&self) -> bool {
        self.status == Some(403) && !self.plan_required()
    }
}

fn client() -> Option<reqwest::Client> {
    crate::http_client::builder().build().ok()
}

fn backend_url() -> String {
    std::env::var("CURSOR_BACKEND_URL")
        .ok()
        .unwrap_or_else(|| "https://api.cursor.com".to_owned())
        .trim_end_matches('/')
        .to_owned()
}

/// `CursorSdkCatalog.request`: a GET with the key, a non-2xx answer read as Cursor's error.
async fn get(client: &reqwest::Client, key: &str, path: &str) -> Result<Value, CatalogError> {
    let failed = || CatalogError {
        status: None,
        code: None,
    };
    let response = client
        .get(format!("{}{path}", backend_url()))
        .bearer_auth(key)
        .send()
        .await
        .map_err(|_| failed())?;
    let status = response.status().as_u16();
    if !(200..300).contains(&status) {
        let body: Value = response.json().await.unwrap_or(Value::Null);
        let error = if body["error"].is_object() {
            &body["error"]
        } else {
            &body
        };
        return Err(CatalogError {
            status: Some(status),
            code: error["code"].as_str().map(str::to_owned),
        });
    }
    response.json().await.map_err(|_| failed())
}

/// `CursorSdkCatalog.read`: the account (dropped when a team blocks it) and the models.
async fn read_catalog(key: &str) -> Result<(Option<Value>, Vec<Value>), CatalogError> {
    let client = client().ok_or(CatalogError {
        status: None,
        code: None,
    })?;
    let (user, models) = tokio::join!(get(&client, key, "/v1/me"), get(&client, key, "/v1/models"));
    let user = match user {
        Ok(user) if user["apiKeyName"].is_string() && user["createdAt"].is_string() => Some(user),
        Ok(_) => {
            return Err(CatalogError {
                status: None,
                code: None,
            });
        }
        Err(error) if error.account_blocked() => None,
        Err(error) => return Err(error),
    };
    let models = models?;
    let items = models["items"].as_array().cloned().ok_or(CatalogError {
        status: None,
        code: None,
    })?;
    Ok((user, items))
}

fn title_case_words(value: &str) -> String {
    value
        .split(|c: char| c.is_whitespace() || c == '_' || c == '-')
        .filter(|part| !part.is_empty())
        .map(|part| {
            let mut chars = part.chars();
            let first = chars
                .next()
                .map(|c| c.to_uppercase().to_string())
                .unwrap_or_default();
            format!("{first}{}", chars.as_str().to_lowercase())
        })
        .collect::<Vec<_>>()
        .join(" ")
}

fn parameter_priority(id: &str) -> u8 {
    match id {
        "effort" | "reasoning" => 0,
        "context" => 1,
        "fast" => 2,
        "thinking" => 3,
        _ => 4,
    }
}

fn option_id(native: &str) -> &str {
    match native {
        "context" => "contextWindow",
        "fast" => "fastMode",
        other => other,
    }
}

fn trimmed_str(value: &Value) -> Option<&str> {
    value
        .as_str()
        .map(str::trim)
        .filter(|text| !text.is_empty())
}

/// `buildCursorCapabilitiesFromSdkModel`.
fn capabilities(model: &Value) -> Value {
    let default_value = |id: &str| -> Option<String> {
        model["variants"]
            .as_array()?
            .iter()
            .find(|variant| variant["isDefault"] == true)?["params"]
            .as_array()?
            .iter()
            .find(|param| param["id"] == id)
            .and_then(|param| param["value"].as_str().map(str::to_owned))
    };
    let mut parameters: Vec<(usize, &Value)> = model["parameters"]
        .as_array()
        .map(|params| params.iter().enumerate().collect())
        .unwrap_or_default();
    parameters.sort_by_key(|(index, parameter)| {
        (
            parameter_priority(parameter["id"].as_str().unwrap_or_default()),
            *index,
        )
    });
    let mut seen = std::collections::HashSet::new();
    let mut descriptors = Vec::new();
    for (_, parameter) in parameters {
        let native = parameter["id"].as_str().unwrap_or_default().trim();
        let id = option_id(native);
        if native.is_empty() || id.is_empty() || !seen.insert(id.to_owned()) {
            continue;
        }
        let values: Vec<(String, String)> = parameter["values"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|entry| {
                let value = trimmed_str(&entry["value"])?.to_owned();
                let label =
                    trimmed_str(&entry["displayName"]).map_or_else(|| value.clone(), str::to_owned);
                Some((value, label))
            })
            .collect();
        if values.is_empty() {
            continue;
        }
        let label = trimmed_str(&parameter["displayName"])
            .map_or_else(|| title_case_words(id), str::to_owned);
        let default = default_value(native);
        let lowered: std::collections::HashSet<String> = values
            .iter()
            .map(|(value, _)| value.to_lowercase())
            .collect();
        if values.len() == 2 && lowered.contains("true") && lowered.contains("false") {
            let mut descriptor = json!({"id": id, "label": label, "type": "boolean"});
            if let Some(current) = default.as_deref().filter(|d| *d == "true" || *d == "false") {
                descriptor["currentValue"] = json!(current == "true");
            }
            descriptors.push(descriptor);
            continue;
        }
        let options: Vec<Value> = values
            .iter()
            .map(|(value, label)| {
                let mut option = json!({"id": value, "label": label});
                if default.as_deref() == Some(value.as_str()) {
                    option["isDefault"] = json!(true);
                }
                option
            })
            .collect();
        let mut descriptor =
            json!({"id": id, "label": label, "type": "select", "options": options});
        if let Some(current) = options
            .iter()
            .find(|option| option["isDefault"] == true)
            .map(|option| option["id"].clone())
        {
            descriptor["currentValue"] = current;
        }
        descriptors.push(descriptor);
    }
    json!({"optionDescriptors": descriptors})
}

/// `buildCursorDiscoveredModelsFromSdk`.
fn discovered_models(models: &[Value]) -> Vec<Value> {
    let mut seen = std::collections::HashSet::new();
    models
        .iter()
        .filter_map(|model| {
            let slug = trimmed_str(&model["id"])?;
            let name = trimmed_str(&model["displayName"])?;
            if !seen.insert(slug.to_owned()) {
                return None;
            }
            let aliases: Vec<&str> = model["aliases"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|alias| alias.as_str().map(str::trim))
                .filter(|alias| !alias.is_empty())
                .collect();
            let mut entry = json!({"slug": slug, "name": name});
            if !aliases.is_empty() {
                entry["aliases"] = json!(aliases);
            }
            entry["isCustom"] = json!(false);
            entry["capabilities"] = capabilities(model);
            Some(entry)
        })
        .collect()
}

/// `providerModelsFromSettings` with empty capabilities for custom models.
pub(crate) fn with_custom_models(models: Vec<Value>, config: &Value) -> Vec<Value> {
    models_with_custom(models, config, &json!({"optionDescriptors": []}))
}

/// A `customModels` setting (`readCustomModelEntries`).
pub(crate) struct CustomModel {
    pub slug: String,
    name: String,
    pub(super) capabilities: Option<Value>,
}

pub(crate) fn custom_model_entries(config: &Value) -> Vec<CustomModel> {
    let mut entries: Vec<CustomModel> = Vec::new();
    let trimmed = |value: &Value| {
        let text = value.as_str()?.trim();
        (!text.is_empty()).then(|| text.to_owned())
    };
    for raw in config["customModels"].as_array().into_iter().flatten() {
        let Some(slug) = trimmed(if raw.is_string() { raw } else { &raw["slug"] }) else {
            continue;
        };
        if entries.iter().any(|entry| entry.slug == slug) {
            continue;
        }
        entries.push(CustomModel {
            name: trimmed(&raw["name"]).unwrap_or_else(|| slug.clone()),
            capabilities: raw["capabilities"].as_object().map(|capabilities| {
                let descriptors = capabilities.get("optionDescriptors");
                json!({"optionDescriptors": descriptors.cloned().unwrap_or_else(|| json!([]))})
            }),
            slug,
        });
    }
    entries
}

/// `providerModelsFromSettings`: the user's models behind the provider's, which take the names the
/// user gave them. A model without its own options gets `capabilities`.
pub(crate) fn models_with_custom(
    mut models: Vec<Value>,
    config: &Value,
    capabilities: &Value,
) -> Vec<Value> {
    let entries = custom_model_entries(config);
    for model in &mut models {
        if let Some(entry) = entries
            .iter()
            .find(|entry| model["slug"] == entry.slug.as_str() && entry.name != entry.slug)
            && let Value::Object(fields) = model
        {
            fields.remove("shortName");
            fields.insert("name".into(), json!(entry.name));
        }
    }
    for entry in entries {
        if models
            .iter()
            .all(|model| model["slug"] != entry.slug.as_str())
        {
            models.push(
                json!({"slug": entry.slug, "name": entry.name, "isCustom": true,
                "capabilities": entry.capabilities.as_ref().unwrap_or(capabilities)}),
            );
        }
    }
    models
}

fn snapshot(
    config: &Value,
    version: Option<&str>,
    status: &str,
    auth: Value,
    message: Option<&str>,
    models: Vec<Value>,
) -> Value {
    let mut fields = json!({
        "installed": true,
        "version": version,
        "status": status,
        "auth": auth,
        "models": with_custom_models(models, config),
        "slashCommands": [{"name": "compact", "description": "Summarize the conversation and reduce context usage"}],
    });
    if let Some(message) = message {
        fields["message"] = json!(message);
    }
    fields
}

/// `checkCursorProviderStatus` and the usage limits a signed-in account adds, with the
/// instance's `CURSOR_API_KEY` or else its Grok Build sign-in (`auth.readApiKey`).
pub async fn probe_cursor(instance_id: &str, instance: &Value, secrets_dir: &Path) -> Value {
    let uses_api_key = super::cursor_auth::configured_key(instance).is_some();
    let key = super::cursor_auth::api_key(secrets_dir, instance_id, instance);
    let mut fields = probe_fields(instance_id, instance, key.as_deref(), !uses_api_key).await;
    if fields["auth"]["status"] == "authenticated" {
        fields["usageLimits"] = usage_limits(instance, key.as_deref()).await;
    }
    fields["setup"] = json!({"canAuthenticate": !uses_api_key, "canInstall": false});
    fields["auth"]["canLogout"] = json!(!uses_api_key);
    fields
}

async fn probe_fields(
    instance_id: &str,
    instance: &Value,
    key: Option<&str>,
    browser: bool,
) -> Value {
    let config = &instance["config"];
    let Some(key) = key.map(str::to_owned) else {
        let mut fields = snapshot(
            config,
            None,
            "error",
            json!({"status": "unauthenticated"}),
            Some("Sign in with Grok Build or add CURSOR_API_KEY in provider settings."),
            Vec::new(),
        );
        fields["slashCommands"] = json!([]);
        return fields;
    };
    let timeout_ms = instance_env_value(instance, "T3CODE_CURSOR_PROBE_TIMEOUT_MS")
        .and_then(|value| value.parse::<u64>().ok())
        .filter(|value| *value > CATALOG_TIMEOUT_MS && *value <= 2_147_483_647)
        .unwrap_or(CATALOG_TIMEOUT_MS);
    let timeout = Duration::from_millis(timeout_ms);
    // api.cursor.com latency is intermittent; one slow read should not flip the provider to error.
    let read = match tokio::time::timeout(timeout, read_catalog(&key)).await {
        Ok(result) => Some(result),
        Err(_) => tokio::time::timeout(timeout, read_catalog(&key)).await.ok(),
    };
    let fallback = || {
        let mut fields = snapshot(config, None, "error", json!({}), None, Vec::new());
        fields["slashCommands"] = json!([]);
        fields
    };
    match read {
        None => {
            let mut fields = fallback();
            fields["auth"] = json!({"status": "unknown"});
            fields["message"] = json!(format!(
                "Cursor SDK catalog request timed out after {timeout_ms}ms."
            ));
            fields
        }
        Some(Err(error)) => {
            eprintln!("cursor: Cursor SDK catalog probe failed");
            let message = if error.authentication() && browser {
                "Grok Build sign-in expired or was rejected. Sign in again in provider settings."
            } else if error.authentication() {
                "Cursor SDK authentication failed. Check CURSOR_API_KEY."
            } else if error.plan_required() && browser {
                "Grok Build needs a paid plan to run in T3 Code. Upgrade this account or sign in with a different one."
            } else if error.plan_required() {
                "Grok Build needs a paid plan to run in T3 Code. Upgrade the account that owns CURSOR_API_KEY or use a key from a paid account."
            } else {
                "Cursor SDK catalog request failed. Check server logs for details."
            };
            let mut fields = fallback();
            fields["auth"] = json!({"status": if error.authentication() { "unauthenticated" } else { "unknown" }});
            fields["message"] = json!(message);
            fields
        }
        Some(Ok((user, models))) => {
            if !models.is_empty() {
                super::cursor::remember_sdk_models(instance_id, models.clone());
            }
            let discovered = discovered_models(&models);
            let email = user
                .as_ref()
                .and_then(|user| trimmed_str(&user["userEmail"]));
            let key_name = user
                .as_ref()
                .and_then(|user| user["apiKeyName"].as_str())
                .map(str::trim)
                .unwrap_or_default();
            let label = if browser {
                "Grok Build account".to_owned()
            } else if key_name.is_empty() {
                "Grok Build API key".to_owned()
            } else {
                format!("Grok Build API key ({key_name})")
            };
            let mut auth = json!({"status": "authenticated",
                "type": if browser { "browser" } else { "api-key" }, "label": label});
            if let Some(email) = email {
                auth["email"] = json!(email);
            }
            let warning = discovered
                .is_empty()
                .then_some("Cursor SDK model discovery returned no built-in models.");
            snapshot(
                config,
                Some(SDK_VERSION),
                if warning.is_some() {
                    "warning"
                } else {
                    "ready"
                },
                auth,
                warning,
                discovered,
            )
        }
    }
}

fn unavailable(checked_at: &str, reason: &str, message: Option<&str>) -> Value {
    let mut unavailable = json!({"reason": reason});
    if let Some(message) = message {
        unavailable["message"] = json!(message);
    }
    json!({"checkedAt": checked_at, "windows": [], "unavailable": unavailable})
}

fn epoch_ms(value: &Value) -> f64 {
    match value {
        Value::Number(number) => number.as_f64().unwrap_or(f64::NAN),
        Value::String(text) if text.trim().is_empty() => 0.0,
        Value::String(text) => text.trim().parse().unwrap_or(f64::NAN),
        Value::Null => f64::NAN,
        _ => f64::NAN,
    }
}

/// `cursorUsageResponseToLimits`.
fn usage_from_response(response: &Value, checked_at: &str) -> Value {
    let end = epoch_ms(&response["billingCycleEnd"]);
    let start = epoch_ms(&response["billingCycleStart"]);
    let resets_at = (end > 0.0 && end.is_finite() && end.abs() <= 8.64e15)
        .then(|| format_iso(end.trunc() as i64));
    let duration = if resets_at.is_some() && start > 0.0 {
        ((end - start) / 60_000.0).round()
    } else {
        0.0
    };
    let mut windows: Vec<Value> = Vec::new();
    if let Some(plan) = response["planUsage"].as_object() {
        for (id, label) in USAGE_WINDOWS {
            let Some(used) = plan
                .get(id)
                .and_then(Value::as_f64)
                .filter(|v| v.is_finite())
            else {
                continue;
            };
            let mut window = json!({"id": id, "kind": "monthly", "label": label,
                "usedPercent": clamp_percent(used)});
            if let Some(resets_at) = &resets_at {
                window["resetsAt"] = json!(resets_at);
            }
            if duration > 0.0 {
                window["windowDurationMins"] = json!(duration as i64);
            }
            windows.push(window);
        }
    }
    if windows.is_empty() {
        return unavailable(checked_at, "unsupported", None);
    }
    windows.sort_by(|a, b| {
        a["id"]
            .as_str()
            .unwrap_or_default()
            .cmp(b["id"].as_str().unwrap_or_default())
    });
    json!({"checkedAt": checked_at, "windows": windows})
}

pub(super) fn clamp_percent(value: f64) -> Value {
    let clamped = value.clamp(0.0, 100.0);
    if clamped.fract() == 0.0 {
        json!(clamped as i64)
    } else {
        json!(clamped)
    }
}

/// `readCursorUsageLimits` (`key` is the configured key or the sign-in's).
pub(super) async fn usage_limits(instance: &Value, key: Option<&str>) -> Value {
    let checked_at = now_iso();
    let read = async {
        let endpoint = str_field(&instance["config"], "apiEndpoint")
            .map(str::trim)
            .filter(|endpoint| !endpoint.is_empty())
            .map(str::to_owned)
            .or_else(|| {
                instance_env_value(instance, "CURSOR_API_ENDPOINT")
                    .map(|endpoint| endpoint.trim().to_owned())
                    .filter(|endpoint| !endpoint.is_empty())
            })
            .unwrap_or_else(|| DEFAULT_API_ENDPOINT.to_owned());
        let endpoint = endpoint.trim_end_matches('/').to_owned();
        let client = client().ok_or(())?;
        let mut token = instance_env_value(instance, "CURSOR_AUTH_TOKEN")
            .map(|token| token.trim().to_owned())
            .filter(|token| !token.is_empty());
        let key = key.map(str::to_owned);
        if token.is_none()
            && let Some(key) = key
        {
            if endpoint != DEFAULT_API_ENDPOINT {
                return Ok(unavailable(
                    &checked_at,
                    "unsupported",
                    Some("Grok Build usage for an API key requires the default Cursor endpoint."),
                ));
            }
            let exchanged: Value = client
                .post(format!("{DEFAULT_API_ENDPOINT}/auth/exchange_user_api_key"))
                .bearer_auth(key)
                .json(&json!({}))
                .send()
                .await
                .map_err(|_| ())?
                .error_for_status()
                .map_err(|_| ())?
                .json()
                .await
                .map_err(|_| ())?;
            token = exchanged["accessToken"]
                .as_str()
                .filter(|token| !token.is_empty())
                .map(str::to_owned);
            if token.is_none() {
                return Err(());
            }
        }
        let Some(token) = token else {
            return Ok(unavailable(&checked_at, "unsupported", None));
        };
        let response: Value = client
            .post(format!(
                "{endpoint}/aiserver.v1.DashboardService/GetCurrentPeriodUsage"
            ))
            .bearer_auth(token)
            .header("connect-protocol-version", "1")
            .header("x-cursor-client-type", "cli")
            .json(&json!({}))
            .send()
            .await
            .map_err(|_| ())?
            .error_for_status()
            .map_err(|_| ())?
            .json()
            .await
            .map_err(|_| ())?;
        let valid_bound = |value: &Value| value.is_null() || value.is_string() || value.is_number();
        if !response.is_object()
            || !valid_bound(&response["billingCycleStart"])
            || !valid_bound(&response["billingCycleEnd"])
        {
            return Err(());
        }
        Ok(usage_from_response(&response, &checked_at))
    };
    match tokio::time::timeout(USAGE_TIMEOUT, read).await {
        Ok(Ok(limits)) => limits,
        _ => unavailable(
            &checked_at,
            "probeFailed",
            Some("Grok Build could not read usage limits."),
        ),
    }
}

/// `buildInitialCursorProviderSnapshot` for an enabled instance.
pub fn initial(provider: &mut Value, instance: Option<&Value>) {
    let uses_api_key = instance
        .and_then(|instance| instance_env_value(instance, "CURSOR_API_KEY"))
        .is_some_and(|key| !key.trim().is_empty());
    if provider["enabled"] == true {
        provider["installed"] = json!(true);
        provider["message"] = json!("Checking Cursor SDK availability...");
        provider["slashCommands"] = json!([{"name": "compact",
            "description": "Summarize the conversation and reduce context usage"}]);
    }
    if let Some(instance) = instance {
        provider["models"] = Value::Array(with_custom_models(Vec::new(), &instance["config"]));
    }
    provider["setup"] = json!({"canAuthenticate": !uses_api_key, "canInstall": false});
    if let Value::Object(auth) = &mut provider["auth"] {
        auth.insert("canLogout".into(), json!(!uses_api_key));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sdk_parameters_become_option_descriptors() {
        let model = json!({"id": "gpt", "displayName": "GPT", "parameters": [
            {"id": "fast", "values": [{"value": "true"}, {"value": "false"}]},
            {"id": "reasoning", "displayName": "Reasoning", "values": [{"value": "low"}, {"value": "medium"}]},
        ], "variants": [{"params": [{"id": "reasoning", "value": "medium"}, {"id": "fast", "value": "false"}], "displayName": "GPT", "isDefault": true}]});
        assert_eq!(
            capabilities(&model),
            json!({"optionDescriptors": [
                {"id": "reasoning", "label": "Reasoning", "type": "select", "options": [
                    {"id": "low", "label": "low"}, {"id": "medium", "label": "medium", "isDefault": true}],
                    "currentValue": "medium"},
                {"id": "fastMode", "label": "Fastmode", "type": "boolean", "currentValue": false},
            ]})
        );
    }

    #[test]
    fn usage_windows_sort_and_clamp() {
        let limits = usage_from_response(
            &json!({"billingCycleStart": "1765584000000", "billingCycleEnd": "1768262400000",
                "planUsage": {"totalPercentUsed": 42.5, "autoPercentUsed": 120}}),
            "now",
        );
        assert_eq!(limits["windows"][0]["id"], "autoPercentUsed");
        assert_eq!(limits["windows"][0]["usedPercent"], 100);
        assert_eq!(limits["windows"][1]["windowDurationMins"], 44640);
    }
}
