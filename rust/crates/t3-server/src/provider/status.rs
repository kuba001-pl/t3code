//! Provider status probes (`ProviderRegistry`, `CodexProvider.checkCodexProviderStatus`,
//! `ClaudeProvider.checkClaudeProviderStatus`, the ACP registry probe): whether each configured
//! instance's CLI is installed, its version, account state, models and usage limits.
//!
//! Probes stay passive: Codex is asked over a bare `codex app-server` (no thread), Claude over a
//! stream-json process that only answers control requests (hooks disabled, no MCP, no session
//! persistence), ACP agents over `initialize` + `session/new`. Drivers this server cannot run yet
//! report their install state honestly with a warning instead of claiming readiness.
//! Snapshots are written to `<home>/caches/<instanceId>.json`, the cache the config reads.

use std::path::Path;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use serde_json::{Map, Value, json};
use tokio::process::Command;
use tokio::sync::watch;

use super::acp::{AcpClient, Spawn};
use super::stream_json::StreamJsonClient;
use super::{claude, codex};
use crate::config::ServerConfig;
use crate::orchestration::str_field;
use crate::server_config::{self, read_settings};
use crate::time::now_iso;

/// The bundled model manifest (`apps/server/src/provider/model-manifest.json`).
const MODEL_MANIFEST: &str =
    include_str!("../../../../../apps/server/src/provider/model-manifest.json");

fn manifest() -> &'static Value {
    static MANIFEST: OnceLock<Value> = OnceLock::new();
    MANIFEST.get_or_init(|| serde_json::from_str(MODEL_MANIFEST).unwrap_or(Value::Null))
}

const PROBE_TIMEOUT: Duration = Duration::from_secs(25);

/// Each driver's presentation and static defaults (`*_PRESENTATION`, `buildServerProvider`
/// inputs that do not come from a probe).
pub fn apply_presentation(provider: &mut Value, instance_id: &str, driver: &str) {
    let modes = |list: &[&str]| json!(list);
    let fields = match driver {
        "codex" | "claudeAgent" => {
            json!({"showInteractionModeToggle": true, "reportsContextWindow": true})
        }
        "cursor" => {
            json!({"supportsConversationRollback": true, "showInteractionModeToggle": true})
        }
        "fx" => json!({"showInteractionModeToggle": false,
            "supportedRuntimeModes": modes(&["approval-required", "auto"]),
            "supportsTextGeneration": false}),
        "kiro" => json!({"showInteractionModeToggle": false,
            "supportedRuntimeModes": modes(&["approval-required", "full-access"])}),
        "muse" => json!({"showInteractionModeToggle": false, "reportsContextWindow": true,
            "supportedRuntimeModes": modes(&["approval-required", "auto", "full-access"])}),
        "pi" => json!({"showInteractionModeToggle": false, "reportsContextWindow": true,
            "supportedRuntimeModes": modes(&["approval-required", "auto-accept-edits", "full-access"])}),
        "antigravity" => {
            json!({"showInteractionModeToggle": false, "supportsConversationRollback": true,
            "supportsTextGeneration": false,
            "supportedRuntimeModes": modes(&["approval-required", "auto-accept-edits", "auto", "full-access"])})
        }
        "acpRegistry" => json!({}),
        _ => json!({"showInteractionModeToggle": false}),
    };
    let Value::Object(object) = provider else {
        return;
    };
    if let Value::Object(fields) = fields {
        for (key, value) in fields {
            object.entry(key).or_insert(value);
        }
    }
    match driver {
        "fx" if object["models"].as_array().is_some_and(Vec::is_empty) => {
            let efforts = [
                ("auto", "Auto"),
                ("low", "Low"),
                ("medium", "Medium"),
                ("high", "High"),
                ("xhigh", "Extra High"),
                ("max", "Max"),
            ];
            let options: Vec<Value> = efforts
                .iter()
                .map(|(id, label)| {
                    let mut option = json!({"id": id, "label": label});
                    if *id == "medium" {
                        option["isDefault"] = json!(true);
                    }
                    option
                })
                .collect();
            object.insert(
                "models".into(),
                json!([{"slug": "default", "name": "Default", "isCustom": false, "isDefault": true,
                    "capabilities": {"optionDescriptors": [{"id": "effort", "label": "Effort",
                        "type": "select", "options": options}]}}]),
            );
        }
        "kiro" | "pi" if object["models"].as_array().is_some_and(Vec::is_empty) => {
            let name = if driver == "kiro" {
                "Kiro default"
            } else {
                "Pi default"
            };
            object.insert(
                "models".into(),
                json!([{"slug": "default", "name": name, "isCustom": false,
                    "capabilities": {"optionDescriptors": []}}]),
            );
        }
        _ => {}
    }
    if driver == "kiro"
        && object["slashCommands"]
            .as_array()
            .is_some_and(Vec::is_empty)
    {
        object.insert(
            "slashCommands".into(),
            json!([{"name": "compact", "description": "Summarize the conversation and reduce context usage"}]),
        );
    }
    if driver == "cursor" {
        object.insert(
            "setup".into(),
            json!({"canAuthenticate": true, "canInstall": false}),
        );
        if let Some(Value::Object(auth)) = object.get_mut("auth") {
            auth.insert("canLogout".into(), json!(true));
        }
    }
    if driver == "opencode" && !object.contains_key("usageLimits") {
        object.insert(
            "usageLimits".into(),
            json!({"checkedAt": now_iso(), "windows": [], "needsUsageAccess": true}),
        );
    }
    if !matches!(driver, "codex" | "claudeAgent") {
        object
            .entry("continuation")
            .or_insert_with(|| json!({"groupKey": format!("{driver}:instance:{instance_id}")}));
    }
}

/// Manifest models a provider marks legacy.
fn mark_legacy(driver: &str, models: &mut [Value]) {
    let legacy: Vec<&str> = manifest()["providers"][driver]["models"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|model| model["status"] == "legacy")
        .filter_map(|model| model["slug"].as_str())
        .collect();
    for model in models {
        if model["slug"]
            .as_str()
            .is_some_and(|slug| legacy.contains(&slug))
            && let Value::Object(object) = model
        {
            object.insert("isLegacy".into(), json!(true));
        }
    }
}

/// The last snapshot a probe wrote for an instance.
pub fn cached_snapshot(caches_dir: &Path, instance_id: &str) -> Option<Value> {
    std::fs::read_to_string(caches_dir.join(format!("{instance_id}.json")))
        .ok()
        .and_then(|text| serde_json::from_str(&text).ok())
}

/// Drivers this server can run turns for.
fn runnable(driver: &str, config: &Value) -> bool {
    match driver {
        "codex" | "claudeAgent" => true,
        "acpRegistry" => str_field(config, "commandPath").is_some(),
        _ => false,
    }
}

/// The provider statuses and a counter that moves whenever a probe round finishes.
pub struct Status {
    config: ServerConfig,
    round: watch::Sender<u64>,
    probing: tokio::sync::Mutex<()>,
}

impl Status {
    pub fn new(config: ServerConfig) -> Arc<Self> {
        Arc::new(Self {
            config,
            round: watch::channel(0).0,
            probing: tokio::sync::Mutex::new(()),
        })
    }

    pub fn subscribe(&self) -> watch::Receiver<u64> {
        self.round.subscribe()
    }

    /// Probes every instance, writes the caches and returns the provider list.
    pub async fn refresh(&self) -> Vec<Value> {
        let _probing = self.probing.lock().await;
        let settings = read_settings(&self.config.settings_path());
        let caches = self.config.caches_dir();
        let _ = std::fs::create_dir_all(&caches);
        let placeholders = server_config::read_providers(Path::new("/nonexistent"), &settings);
        let configured = settings
            .get("providerInstances")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        let probes = placeholders.into_iter().map(|placeholder| {
            let instance_id = str_field(&placeholder, "instanceId")
                .unwrap_or_default()
                .to_owned();
            let config = configured
                .get(&instance_id)
                .and_then(|instance| instance.get("config"))
                .cloned()
                .unwrap_or(Value::Null);
            let cwd = self.config.cwd.clone();
            async move {
                let snapshot = probe_instance(placeholder, &config, &cwd).await;
                (instance_id, snapshot)
            }
        });
        for (instance_id, snapshot) in futures_util::future::join_all(probes).await {
            if let Ok(text) = serde_json::to_string_pretty(&snapshot) {
                let _ = std::fs::write(caches.join(format!("{instance_id}.json")), text);
            }
        }
        self.round.send_modify(|round| *round += 1);
        server_config::read_providers(&caches, &settings)
    }
}

async fn probe_instance(placeholder: Value, config: &Value, cwd: &Path) -> Value {
    let driver = str_field(&placeholder, "driver")
        .unwrap_or_default()
        .to_owned();
    let instance_id = str_field(&placeholder, "instanceId")
        .unwrap_or_default()
        .to_owned();
    let mut snapshot = placeholder;
    if snapshot["enabled"] != true {
        return snapshot;
    }
    let probed = tokio::time::timeout(PROBE_TIMEOUT, async {
        match driver.as_str() {
            "codex" => probe_codex(config, cwd).await,
            "claudeAgent" => probe_claude(config, cwd).await,
            "acpRegistry" if runnable(&driver, config) => probe_acp(config, cwd).await,
            _ => probe_binary_only(&driver, config, cwd).await,
        }
    })
    .await;
    let fields = match probed {
        Ok(fields) => fields,
        Err(_) => json!({
            "installed": true,
            "status": "error",
            "auth": {"status": "unknown"},
            "message": format!("Timed out after {}s while checking provider status.", PROBE_TIMEOUT.as_secs()),
        }),
    };
    if let (Value::Object(snapshot), Value::Object(fields)) = (&mut snapshot, fields) {
        snapshot.remove("message");
        snapshot.extend(fields);
        snapshot.insert("checkedAt".into(), json!(now_iso()));
        snapshot.insert("instanceId".into(), json!(instance_id));
        snapshot.insert("driver".into(), json!(driver));
    }
    if let Some(models) = snapshot["models"].as_array_mut() {
        mark_legacy(&driver, models);
    }
    snapshot
}

/// `parseCliVersionResult`: the first `x.y.z` in a version banner.
fn parse_version(text: &str) -> Option<String> {
    text.split(|c: char| c.is_whitespace() || c == '(' || c == ')')
        .map(|token| token.trim_start_matches('v'))
        .find(|token| {
            let parts: Vec<&str> = token.split('.').collect();
            parts.len() >= 3
                && parts[..3]
                    .iter()
                    .all(|p| p.chars().all(|c| c.is_ascii_digit()) && !p.is_empty())
        })
        .map(str::to_owned)
}

async fn run_version(binary: &str, cwd: &Path) -> Result<(bool, Option<String>), std::io::Error> {
    let output = tokio::time::timeout(
        Duration::from_secs(20),
        Command::new(binary)
            .arg("--version")
            .current_dir(cwd)
            .stdin(std::process::Stdio::null())
            .kill_on_drop(true)
            .output(),
    )
    .await
    .map_err(|_| std::io::Error::new(std::io::ErrorKind::TimedOut, "timed out"))??;
    let text = String::from_utf8_lossy(&output.stdout);
    Ok((output.status.success(), parse_version(&text)))
}

fn semver(text: &str) -> Option<(u64, u64, u64)> {
    let core = text.split(['-', '+']).next()?;
    let mut parts = core.split('.').map(|p| p.parse::<u64>().ok());
    Some((parts.next()??, parts.next()??, parts.next()??))
}

/// Whether `version` satisfies a manifest range such as `>=0.156.0 <0.160.0`.
fn in_range(version: &str, range: &str) -> bool {
    let Some(version) = semver(version) else {
        return false;
    };
    range.split_whitespace().all(|clause| {
        let (op, bound) = [">=", "<=", ">", "<", "="]
            .iter()
            .find_map(|op| clause.strip_prefix(op).map(|rest| (*op, rest)))
            .unwrap_or(("=", clause));
        let Some(bound) = semver(bound) else {
            return true;
        };
        match op {
            ">=" => version >= bound,
            "<=" => version <= bound,
            ">" => version > bound,
            "<" => version < bound,
            _ => version == bound,
        }
    })
}

/// `compatibilityAdvisory` from the manifest's compatibility policy.
fn compatibility_advisory(driver: &str, version: Option<&str>) -> Option<Value> {
    let entry = manifest()["compatibility"]
        .as_array()?
        .iter()
        .find(|entry| entry["driver"] == driver)?;
    let status = version
        .and_then(|version| {
            entry["ranges"]
                .as_array()?
                .iter()
                .find(|range| in_range(version, range["range"].as_str().unwrap_or_default()))
                .and_then(|range| range["status"].as_str())
        })
        .unwrap_or("unknown");
    Some(json!({
        "status": status,
        "message": null,
        "recommendedVersion": entry.get("recommendedVersion").cloned().unwrap_or(Value::Null),
        "recommendedRange": entry["recommendedRange"],
        "latestVersionStatus": "supported",
    }))
}

/// Manifest models that need a newer CLI than the installed one.
fn update_required_models(driver: &str, adapter: &str, version: Option<&str>) -> Vec<Value> {
    let Some(version) = version else {
        return Vec::new();
    };
    manifest()["providers"][driver]["models"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|model| {
            let min = model["adapter"][adapter]["minVersion"].as_str()?;
            (!in_range(version, &format!(">={min}")))
                .then(|| json!({"slug": model["slug"], "name": model["name"], "minVersion": min}))
        })
        .collect()
}

// ---------------------------------------------------------------- Codex

const REASONING_LABELS: [(&str, &str); 8] = [
    ("none", "None"),
    ("minimal", "Minimal"),
    ("low", "Low"),
    ("medium", "Medium"),
    ("high", "High"),
    ("xhigh", "Extra High"),
    ("max", "Max"),
    ("ultra", "Ultra"),
];

fn label_for(table: &[(&str, &str)], id: &str) -> String {
    table
        .iter()
        .find(|(key, _)| *key == id)
        .map_or_else(|| id.to_owned(), |(_, label)| (*label).to_owned())
}

/// `mapCodexModelCapabilities`.
pub fn codex_model_capabilities(model: &Value) -> Value {
    let slug = model["model"].as_str().unwrap_or_default();
    let default_effort = if slug.contains("astra") && slug.starts_with("gpt-6-astra") {
        Some("medium")
    } else {
        model["defaultReasoningEffort"].as_str()
    };
    let efforts: Vec<Value> = model["supportedReasoningEfforts"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|effort| effort["reasoningEffort"].as_str())
        .map(|id| {
            let mut option = json!({"id": id, "label": label_for(&REASONING_LABELS, id)});
            if Some(id) == default_effort {
                option["isDefault"] = json!(true);
            }
            option
        })
        .collect();
    let mut descriptors = Vec::new();
    if !efforts.is_empty() {
        let mut descriptor = json!({"id": "reasoningEffort", "label": "Reasoning", "type": "select", "options": efforts});
        if let Some(default) = descriptor["options"]
            .as_array()
            .and_then(|o| o.iter().find(|o| o["isDefault"] == true))
            .map(|o| o["id"].clone())
        {
            descriptor["currentValue"] = default;
        }
        descriptors.push(descriptor);
    }
    let tiers: Vec<Value> = match model["serviceTiers"].as_array() {
        Some(tiers) if !tiers.is_empty() => tiers.clone(),
        _ => model["additionalSpeedTiers"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .map(|id| json!({"id": id, "name": if id == "fast" { "Fast" } else { id }, "description": ""}))
            .collect(),
    };
    if !tiers.is_empty() {
        let catalog_default = model["defaultServiceTier"]
            .as_str()
            .filter(|tier| tiers.iter().any(|t| t["id"] == *tier));
        let default = catalog_default.unwrap_or("default");
        let mut options = vec![json!({"id": "default", "label": "Standard"})];
        if default == "default" {
            options[0]["isDefault"] = json!(true);
        }
        for tier in &tiers {
            let id = tier["id"].as_str().unwrap_or_default();
            let mut option = json!({"id": id, "label": tier["name"]});
            let description = if id == "ultrafast" {
                "Even faster, more expensive"
            } else {
                tier["description"].as_str().unwrap_or_default()
            };
            if !description.is_empty() {
                option["description"] = json!(description);
            }
            if id == default {
                option["isDefault"] = json!(true);
            }
            options.push(option);
        }
        descriptors.push(
            json!({"id": "serviceTier", "label": "Service Tier", "type": "select",
            "options": options, "currentValue": default}),
        );
    }
    let programs: Vec<&str> = model["availableAccessPrograms"]["cyber"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect();
    if !programs.is_empty() {
        let has_standard = programs.contains(&"standard");
        let default = if has_standard {
            "standard"
        } else {
            programs[0]
        };
        let mut list = programs.clone();
        if !has_standard {
            list.insert(0, "standard");
        }
        let labels = [
            ("standard", "Standard"),
            ("daybreakBlue", "Daybreak Blue"),
            ("daybreakRed", "Daybreak Red"),
        ];
        let options: Vec<Value> = list
            .iter()
            .map(|program| {
                let mut option = json!({"id": program, "label": label_for(&labels, program)});
                if *program == default {
                    option["isDefault"] = json!(true);
                }
                option
            })
            .collect();
        descriptors.push(json!({"id": "cyberAccessProgram", "label": "Cyber Access",
            "type": "select", "options": options, "currentValue": default}));
    }
    json!({"optionDescriptors": descriptors})
}

/// `codexPlanLabel`.
fn codex_plan_label(plan: Option<&str>) -> Option<&'static str> {
    Some(match plan? {
        "free" => "ChatGPT Free Subscription",
        "go" => "ChatGPT Go Subscription",
        "plus" => "ChatGPT Plus Subscription",
        "pro" => "ChatGPT Pro 200 Subscription",
        "prolite" => "ChatGPT Pro 100 Subscription",
        "promax" => "ChatGPT Pro 500 Subscription",
        "self_serve_business_prolite" => "ChatGPT Business Premium Subscription",
        "team" | "self_serve_business_usage_based" | "business" => "ChatGPT Business Subscription",
        "ent26" | "enterprise_cbp_automation" | "enterprise_cbp_usage_based" | "enterprise" => {
            "ChatGPT Enterprise Subscription"
        }
        "edu" | "edu_plus" | "edu_pro" => "ChatGPT Edu Subscription",
        "unknown" => "ChatGPT Subscription",
        _ => return None,
    })
}

fn codex_usage_window(id: &str, window: &Value) -> Option<Value> {
    if !window.is_object() {
        return None;
    }
    let (kind, label) = if id == "primary" {
        ("session", "Session")
    } else {
        ("weekly", "Weekly")
    };
    let mut entry =
        json!({"id": id, "kind": kind, "label": label, "usedPercent": window["usedPercent"]});
    if !window["windowDurationMins"].is_null() {
        entry["windowDurationMins"] = window["windowDurationMins"].clone();
    }
    if let Some(resets) = window["resetsAt"].as_i64() {
        entry["resetsAt"] = json!(crate::time::format_iso(resets * 1000));
    }
    Some(entry)
}

async fn probe_codex(config: &Value, cwd: &Path) -> Value {
    let launch = codex::launch(config);
    let spawned = AcpClient::spawn_with(&Spawn {
        command: &launch.binary,
        args: &launch.args,
        cwd,
        env: launch.env,
        env_remove: Vec::new(),
        jsonrpc_member: false,
        log_label: "codex probe",
    });
    let Ok((client, _inbound)) = spawned else {
        return json!({"installed": false, "version": null, "status": "error",
            "auth": {"status": "unknown"},
            "message": "Codex CLI (`codex`) was not found on PATH."});
    };
    let result = probe_codex_client(&client, cwd).await;
    client.shutdown(Duration::from_secs(5)).await;
    result
}

async fn probe_codex_client(client: &AcpClient, cwd: &Path) -> Value {
    let initialize = match client
        .request("initialize", codex::initialize_params(false))
        .await
    {
        Ok(initialize) => initialize,
        Err(error) => {
            return json!({"installed": true, "version": null, "status": "error",
                "auth": {"status": "unknown"},
                "message": format!("Codex app-server failed to start: {error}")});
        }
    };
    let _ = client.notify("initialized", Value::Null).await;
    let version = initialize["userAgent"]
        .as_str()
        .and_then(|agent| agent.split_once('/'))
        .and_then(|(_, rest)| rest.split_whitespace().next())
        .map(str::to_owned);
    let account = client
        .request("account/read", json!({}))
        .await
        .unwrap_or(Value::Null);
    let cwd_text = cwd.display().to_string();
    let (skills, models, config) = tokio::join!(
        client.request("skills/list", json!({"cwds": [cwd_text]})),
        async {
            let mut models = Vec::new();
            let mut cursor: Option<String> = None;
            loop {
                let params = cursor
                    .as_ref()
                    .map_or_else(|| json!({}), |c| json!({"cursor": c}));
                let Ok(page) = client.request("model/list", params).await else {
                    break;
                };
                models.extend(page["data"].as_array().cloned().unwrap_or_default());
                cursor = page["nextCursor"].as_str().map(str::to_owned);
                if cursor.is_none() {
                    break;
                }
            }
            models
        },
        client.request("config/read", json!({"includeLayers": false})),
    );
    let config = config.map(|c| c["config"].clone()).unwrap_or(Value::Null);
    let account_info = &account["account"];
    let authenticated = !account_info.is_null() || account["requiresOpenaiAuth"] == false;
    let rate_limits = if account_info["type"] == "chatgpt" {
        client
            .request("account/rateLimits/read", Value::Null)
            .await
            .ok()
    } else {
        None
    };
    let mut fields = Map::new();
    fields.insert("installed".into(), json!(true));
    fields.insert("version".into(), json!(version));
    let compat = compatibility_advisory("codex", version.as_deref());
    if !authenticated {
        fields.insert("status".into(), json!("error"));
        fields.insert("auth".into(), json!({"status": "unauthenticated"}));
        fields.insert(
            "message".into(),
            json!("Codex is not signed in. Run `codex login`, then try again."),
        );
        return Value::Object(fields);
    }
    let mut auth = json!({"status": "authenticated"});
    match account_info["type"].as_str() {
        Some("chatgpt") => {
            auth["type"] = json!("chatgpt");
            let usage_plan = rate_limits
                .as_ref()
                .and_then(|r| r["rateLimits"]["planType"].as_str())
                .filter(|plan| *plan != "unknown");
            if let Some(label) =
                codex_plan_label(usage_plan).or(codex_plan_label(account_info["planType"].as_str()))
            {
                auth["label"] = json!(label);
            }
            if let Some(email) = account_info["email"].as_str() {
                auth["email"] = json!(email);
            }
            if let Some(workspace) = account["workspaceRouting"]["chatgptAccountId"].as_str() {
                auth["workspaceId"] = json!(workspace);
            }
        }
        Some("apiKey") => {
            auth["type"] = json!("apiKey");
            auth["label"] = json!("OpenAI API Key");
        }
        Some("amazonBedrock") => {
            auth["type"] = json!("amazonBedrock");
            auth["label"] = json!("Amazon Bedrock");
        }
        _ => {}
    }
    let mut model_list: Vec<Value> = models
        .iter()
        .map(|model| {
            let mut entry =
                json!({"slug": model["model"], "name": model["displayName"], "isCustom": false});
            if model["isDefault"] == true {
                entry["isDefault"] = json!(true);
            }
            if model["inputModalities"]
                .as_array()
                .is_some_and(|m| m.iter().any(|m| m == "audio"))
            {
                entry["supportsAudioInput"] = json!(true);
            }
            entry["capabilities"] = codex_model_capabilities(model);
            entry
        })
        .collect();
    // The configured service tier is each model's default (`applyConfiguredCodexServiceTier`).
    if let Some(tier) = config["service_tier"].as_str() {
        for model in &mut model_list {
            if let Some(descriptor) = model["capabilities"]["optionDescriptors"]
                .as_array_mut()
                .and_then(|d| d.iter_mut().find(|d| d["id"] == "serviceTier"))
            {
                let pick = descriptor["options"].as_array().and_then(|options| {
                    options
                        .iter()
                        .find(|o| o["id"] == tier || (tier == "fast" && o["id"] == "priority"))
                        .map(|o| o["id"].clone())
                });
                if let Some(pick) = pick {
                    descriptor["currentValue"] = pick.clone();
                    for option in descriptor["options"].as_array_mut().into_iter().flatten() {
                        if let Value::Object(option) = option {
                            option.remove("isDefault");
                            if option.get("id") == Some(&pick) {
                                option.insert("isDefault".into(), json!(true));
                            }
                        }
                    }
                }
            }
        }
    }
    let skill_entries = skills.ok().map(|response| {
        let data = response["data"].as_array().cloned().unwrap_or_default();
        let matching = data.iter().find(|entry| entry["cwd"] == cwd_text);
        let list: Vec<Value> = match matching {
            Some(entry) => entry["skills"].as_array().cloned().unwrap_or_default(),
            None => data
                .iter()
                .flat_map(|entry| entry["skills"].as_array().cloned().unwrap_or_default())
                .collect(),
        };
        list.iter()
            .map(|skill| {
                let mut entry = json!({"name": skill["name"], "path": skill["path"], "enabled": skill["enabled"]});
                if let Some(d) = skill["description"].as_str().filter(|d| !d.is_empty()) {
                    entry["description"] = json!(d);
                }
                if let Some(scope) = skill["scope"].as_str() {
                    entry["scope"] = json!(scope);
                }
                if let Some(name) = skill["interface"]["displayName"].as_str() {
                    entry["displayName"] = json!(name);
                }
                if let Some(short) = skill["shortDescription"]
                    .as_str()
                    .or(skill["interface"]["shortDescription"].as_str())
                {
                    entry["shortDescription"] = json!(short);
                }
                entry
            })
            .collect::<Vec<_>>()
    });
    fields.insert("status".into(), json!("ready"));
    fields.insert("auth".into(), auth);
    fields.insert(
        "setup".into(),
        json!({"canAuthenticate": true, "canInstall": false}),
    );
    fields.insert("models".into(), Value::Array(model_list));
    fields.insert(
        "slashCommands".into(),
        json!([
            {"name": "compact", "description": "Summarize the conversation and reduce context usage"},
            {"name": "goal", "description": "Set a goal Codex keeps working toward until it is done",
                "input": {"hint": "Objective, or pause, resume, clear"}},
            {"name": "feedback", "description": "Send this thread and Codex logs to OpenAI",
                "input": {"hint": "Describe the issue (optional)"}},
        ]),
    );
    fields.insert("skills".into(), json!(skill_entries.unwrap_or_default()));
    if let Some(limits) = rate_limits {
        let snapshot = &limits["rateLimits"];
        let windows: Vec<Value> = ["primary", "secondary"]
            .iter()
            .filter_map(|id| codex_usage_window(id, &snapshot[*id]))
            .collect();
        fields.insert(
            "usageLimits".into(),
            json!({
                "checkedAt": now_iso(),
                "windows": windows,
                "resetCredits": {"availableCount": limits["rateLimitResetCredits"]["availableCount"].as_i64().unwrap_or(0)},
            }),
        );
    }
    let required = update_required_models("codex", "codex", version.as_deref());
    if !required.is_empty() {
        fields.insert("updateRequiredModels".into(), Value::Array(required));
    }
    let home = initialize["codexHome"].as_str().unwrap_or("~/.codex");
    fields.insert(
        "continuation".into(),
        json!({"groupKey": format!("codex:home:{home}")}),
    );
    if let Some(compat) = compat {
        fields.insert("compatibilityAdvisory".into(), compat);
    }
    Value::Object(fields)
}

// ---------------------------------------------------------------- Claude

/// `withUltracodeToggle`: Ultracode is its own switch, not a reasoning level.
fn with_ultracode_toggle(capabilities: &Value) -> Value {
    let mut descriptors = Vec::new();
    for descriptor in capabilities["optionDescriptors"]
        .as_array()
        .into_iter()
        .flatten()
    {
        if descriptor["id"] == "effort"
            && descriptor["options"]
                .as_array()
                .is_some_and(|options| options.iter().any(|o| o["id"] == "ultracode"))
        {
            let mut effort = descriptor.clone();
            if let Some(options) = effort["options"].as_array_mut() {
                options.retain(|o| o["id"] != "ultracode");
            }
            descriptors.push(effort);
            descriptors.push(json!({"id": "ultracode", "label": "Ultracode", "type": "boolean"}));
        } else {
            descriptors.push(descriptor.clone());
        }
    }
    json!({"optionDescriptors": descriptors})
}

/// The bundled Claude catalog models the installed CLI can run.
pub fn claude_catalog_models(version: Option<&str>) -> Vec<Value> {
    let provider = &manifest()["providers"]["claudeAgent"];
    let default = provider["defaults"]["chat"].as_str().unwrap_or_default();
    provider["models"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|model| {
            match (
                version,
                model["adapter"]["claudeCode"]["minVersion"].as_str(),
            ) {
                (Some(version), Some(min)) => in_range(version, &format!(">={min}")),
                _ => true,
            }
        })
        .map(|model| {
            let profile = model["profile"].as_str().unwrap_or_default();
            let capabilities = &provider["profiles"][profile]["capabilities"];
            let mut entry = json!({"slug": model["slug"], "name": model["name"]});
            if let Some(aliases) = model.get("aliases") {
                entry["aliases"] = aliases.clone();
            }
            entry["isCustom"] = json!(false);
            if model["slug"] == default {
                entry["isDefault"] = json!(true);
            }
            entry["capabilities"] = if capabilities.is_null() {
                json!({"optionDescriptors": []})
            } else {
                with_ultracode_toggle(capabilities)
            };
            entry
        })
        .collect()
}

fn claude_catalog_entry(model: &str) -> Option<(&'static Value, &'static Value)> {
    let provider = &manifest()["providers"]["claudeAgent"];
    let entry = provider["models"].as_array()?.iter().find(|m| {
        m["slug"] == model
            || m["aliases"]
                .as_array()
                .is_some_and(|a| a.iter().any(|x| x == model))
    })?;
    Some((entry, &provider["profiles"][entry["profile"].as_str()?]))
}

pub fn claude_in_catalog(model: &str) -> bool {
    claude_catalog_entry(model).is_some()
}

/// A select option's current value: the selection when the model offers it, else its default.
fn claude_option_value(profile: &Value, id: &str, options: &Value) -> Option<String> {
    let descriptor = profile["capabilities"]["optionDescriptors"]
        .as_array()?
        .iter()
        .find(|d| d["id"] == id)?;
    let choices = descriptor["options"].as_array()?;
    let selected = options
        .as_array()
        .and_then(|list| list.iter().find(|o| o["id"] == id))
        .and_then(|o| o["value"].as_str())
        .filter(|value| choices.iter().any(|c| c["id"] == *value));
    selected
        .or_else(|| {
            choices
                .iter()
                .find(|c| c["isDefault"] == true)
                .and_then(|c| c["id"].as_str())
        })
        .map(str::to_owned)
}

/// `resolveClaudeCatalogContextWindowTokens`: the fixed window, else the selected window's size.
pub fn claude_context_window(model: &str, options: &Value) -> Option<i64> {
    let (_, profile) = claude_catalog_entry(model)?;
    let runtime = &profile["adapter"]["claudeCode"];
    if let Some(fixed) = runtime["fixedContextWindowTokens"].as_i64() {
        return Some(fixed);
    }
    let window = claude_option_value(profile, "contextWindow", options)?;
    runtime["contextWindowTokens"][window.as_str()].as_i64()
}

/// `resolveClaudeCatalogEffort` then `normalizeClaudeCatalogEffort`: the effort Claude Code is
/// launched with (the catalog's `effortMap` renames or drops some levels).
pub fn claude_effort(model: &str, options: &Value) -> Option<String> {
    let raw = options
        .as_array()
        .and_then(|list| list.iter().find(|o| o["id"] == "effort"))
        .and_then(|o| o["value"].as_str());
    let Some((_, profile)) = claude_catalog_entry(model) else {
        return raw
            .map(str::trim)
            .filter(|e| ["low", "medium", "high", "xhigh", "max"].contains(e))
            .map(str::to_owned);
    };
    let effort = claude_option_value(profile, "effort", options)?;
    match profile["adapter"]["claudeCode"]["effortMap"].get(&effort) {
        Some(mapped) => mapped.as_str().map(str::to_owned),
        None => Some(effort),
    }
}

/// `resolveClaudeCatalogApiModelId`: the canonical slug plus any option suffix (`[1m]`).
pub fn claude_api_model(model: &str, options: &Value) -> String {
    let Some((entry, profile)) = claude_catalog_entry(model) else {
        return model.to_owned();
    };
    let slug = entry["slug"].as_str().unwrap_or(model);
    if let Some(suffixes) = profile["adapter"]["claudeCode"]["modelSuffixes"].as_object() {
        for (option, values) in suffixes {
            if let Some(suffix) = claude_option_value(profile, option, options)
                .and_then(|value| values[value.as_str()].as_str().map(str::to_owned))
            {
                return format!("{slug}{suffix}");
            }
        }
    }
    slug.to_owned()
}

const CLAUDE_EFFORT_LABELS: [(&str, &str); 5] = [
    ("low", "Low"),
    ("medium", "Medium"),
    ("high", "High"),
    ("xhigh", "Extra High"),
    ("max", "Max"),
];

/// `claudeReportedModels`: models the CLI lists that the catalog does not.
fn claude_reported_models(catalog: &[Value], reported: &[Value]) -> Vec<Value> {
    let strip = |id: &str| id.trim_end_matches("[1m]").to_lowercase();
    let mut known: std::collections::HashSet<String> = catalog
        .iter()
        .flat_map(|model| {
            let mut ids = vec![model["slug"].as_str().unwrap_or_default().to_owned()];
            ids.extend(
                model["aliases"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|a| a.as_str().map(str::to_owned)),
            );
            ids
        })
        .map(|id| strip(&id))
        .collect();
    let mut models = Vec::new();
    for info in reported {
        let slug = info["value"].as_str().unwrap_or_default().trim();
        if slug.is_empty() || slug == "default" {
            continue;
        }
        let ids: Vec<String> = [Some(slug), info["resolvedModel"].as_str()]
            .into_iter()
            .flatten()
            .map(strip)
            .filter(|id| !id.is_empty())
            .collect();
        if ids.iter().any(|id| known.contains(id)) {
            continue;
        }
        known.extend(ids);
        let efforts: Vec<&str> = if info["supportsEffort"] == true {
            info["supportedEffortLevels"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .collect()
        } else {
            Vec::new()
        };
        let descriptors = if efforts.is_empty() {
            json!([])
        } else {
            let mut options = vec![json!({"id": "default", "label": "Default", "isDefault": true})];
            options.extend(
                efforts
                    .iter()
                    .map(|id| json!({"id": id, "label": label_for(&CLAUDE_EFFORT_LABELS, id)})),
            );
            json!([{"id": "effort", "label": "Reasoning", "type": "select", "options": options}])
        };
        let name = info["displayName"]
            .as_str()
            .map(str::trim)
            .filter(|n| !n.is_empty())
            .unwrap_or(slug);
        models.push(json!({"slug": slug, "name": name, "isCustom": false,
            "capabilities": {"optionDescriptors": descriptors}}));
    }
    models
}

async fn probe_claude(config: &Value, cwd: &Path) -> Value {
    let launch = claude::launch_base(config);
    let version = match run_version(&launch.binary, cwd).await {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return json!({"installed": false, "version": null, "status": "error",
                "auth": {"status": "unknown"},
                "models": claude_catalog_models(None),
                "message": "Claude Agent CLI (`claude`) was not found on PATH."});
        }
        Err(_) => {
            return json!({"installed": true, "version": null, "status": "error",
                "auth": {"status": "unknown"},
                "message": "Failed to execute Claude Agent CLI health check."});
        }
        Ok((false, version)) => {
            return json!({"installed": true, "version": version, "status": "error",
                "auth": {"status": "unknown"},
                "message": "Claude Agent CLI is installed but failed to run."});
        }
        Ok((true, version)) => version,
    };
    let catalog = claude_catalog_models(version.as_deref());
    let mut fields = Map::new();
    fields.insert("installed".into(), json!(true));
    fields.insert("version".into(), json!(version));
    fields.insert(
        "setup".into(),
        json!({"canAuthenticate": true, "canInstall": false}),
    );
    let home = launch
        .env
        .iter()
        .find(|(k, _)| k == "CLAUDE_CONFIG_DIR")
        .map(|(_, v)| v.clone())
        .unwrap_or_else(|| codex::expand_home("~/.claude"));
    fields.insert(
        "continuation".into(),
        json!({"groupKey": format!("claude:home:{home}")}),
    );
    if let Some(compat) = compatibility_advisory("claudeAgent", version.as_deref()) {
        fields.insert("compatibilityAdvisory".into(), compat);
    }
    let compact = json!({"name": "compact", "description": "Summarize the conversation and reduce context usage",
        "input": {"hint": "<optional custom summarization instructions>"}});
    // The capabilities probe: a stream-json process that only answers control requests.
    let mut args = claude::stream_json_args();
    args.extend([
        "--setting-sources=user,project,local".to_owned(),
        "--strict-mcp-config".to_owned(),
        "--no-session-persistence".to_owned(),
        "--settings".to_owned(),
        r#"{"disableAllHooks":true}"#.to_owned(),
    ]);
    let probe = async {
        let (client, _inbound) = StreamJsonClient::spawn(&launch.binary, &args, cwd, &launch.env)?;
        let initialize = client
            .control(json!({"subtype": "initialize", "systemPrompt": [""]}))
            .await;
        let usage = client
            .control(json!({"subtype": "get_usage", "skip_behaviors": true}))
            .await;
        let settings = client.control(json!({"subtype": "get_settings"})).await;
        client.close().await;
        Ok::<_, super::stream_json::StreamError>((initialize?, usage.ok(), settings.ok()))
    };
    let Ok((initialize, usage, settings)) = probe.await else {
        fields.insert("status".into(), json!("warning"));
        fields.insert("auth".into(), json!({"status": "unknown"}));
        fields.insert("models".into(), Value::Array(catalog));
        fields.insert("slashCommands".into(), json!([compact]));
        fields.insert(
            "message".into(),
            json!("Claude Agent CLI failed while checking account status."),
        );
        return Value::Object(fields);
    };
    let reported = initialize["models"].as_array().cloned().unwrap_or_default();
    let mut models = catalog.clone();
    models.extend(claude_reported_models(&catalog, &reported));
    let mut commands = vec![compact];
    for command in initialize["commands"].as_array().into_iter().flatten() {
        let Some(name) = command["name"].as_str() else {
            continue;
        };
        if commands.iter().any(|c| c["name"] == name) {
            continue;
        }
        let mut entry = json!({"name": name, "description": command["description"]});
        if let Some(hint) = command["argumentHint"].as_str().filter(|h| !h.is_empty()) {
            entry["input"] = json!({"hint": hint});
        }
        commands.push(entry);
    }
    let account = &initialize["account"];
    let base_url = settings
        .as_ref()
        .and_then(|s| s["effective"]["env"]["ANTHROPIC_BASE_URL"].as_str())
        .map(str::to_owned)
        .or_else(|| std::env::var("ANTHROPIC_BASE_URL").ok());
    let endpoint = base_url
        .as_deref()
        .and_then(|url| url::Url::parse(url.trim()).ok())
        .filter(|url| {
            !url.host_str()
                .is_some_and(|host| host == "api.anthropic.com" || host.ends_with(".anthropic.com"))
        })
        .map(|url| url.origin().ascii_serialization());
    let token_source = account["tokenSource"].as_str();
    let api_key_source = account["apiKeySource"].as_str();
    let api_provider = account["apiProvider"].as_str();
    let subscription = account["subscriptionType"]
        .as_str()
        .or(usage.as_ref().and_then(|u| u["subscription_type"].as_str()));
    let email = account["email"].as_str();
    let has_key = api_key_source.is_some_and(|s| s != "none");
    let authenticated = api_provider.is_some_and(|p| p != "firstParty")
        || token_source != Some("none")
        || has_key
        || email.is_some()
        || subscription.is_some();
    if endpoint.is_none() && !authenticated {
        fields.insert("status".into(), json!("error"));
        fields.insert("auth".into(), json!({"status": "unauthenticated"}));
        fields.insert("models".into(), Value::Array(models));
        fields.insert("slashCommands".into(), Value::Array(commands));
        fields.insert("message".into(), json!("Claude Code is not signed in. Sign in to Claude Code in this provider's settings, or run `claude auth login`, then try again."));
        return Value::Object(fields);
    }
    let mut auth = json!({"status": "authenticated"});
    if let Some(email) = email {
        auth["email"] = json!(email);
    }
    if api_provider == Some("bedrock") {
        auth["type"] = json!("bedrock");
        auth["label"] = json!("Amazon Bedrock");
    } else if let Some(endpoint) = &endpoint {
        auth["type"] = json!("customEndpoint");
        auth["label"] = json!("Custom API endpoint");
        auth["endpoint"] = json!(endpoint);
    } else if has_key || matches!(token_source, Some("apiKey" | "ANTHROPIC_API_KEY")) {
        auth["type"] = json!("apiKey");
        auth["label"] = json!("Claude API Key");
    } else if let Some(subscription) = subscription {
        auth["type"] = json!(subscription);
        auth["label"] = json!(format!("Claude {} Subscription", title_case(subscription)));
    }
    let usage_limits = match usage.as_ref() {
        Some(usage) if usage["rate_limits_available"] == true => {
            json!({"checkedAt": now_iso(), "windows": []})
        }
        Some(_) => {
            json!({"checkedAt": now_iso(), "windows": [], "unavailable": {"reason": "unsupported"}})
        }
        None => {
            json!({"checkedAt": now_iso(), "windows": [], "unavailable": {"reason": "probeFailed"}})
        }
    };
    fields.insert("status".into(), json!("ready"));
    fields.insert("auth".into(), auth);
    fields.insert("models".into(), Value::Array(models));
    fields.insert("slashCommands".into(), Value::Array(commands));
    fields.insert("usageLimits".into(), usage_limits);
    Value::Object(fields)
}

fn title_case(value: &str) -> String {
    value
        .split(|c: char| c.is_whitespace() || c == '_' || c == '-')
        .filter(|p| !p.is_empty())
        .map(|p| {
            let mut chars = p.chars();
            chars.next().map_or_else(String::new, |first| {
                first.to_uppercase().collect::<String>() + &chars.as_str().to_lowercase()
            })
        })
        .collect::<Vec<_>>()
        .join(" ")
}

// ---------------------------------------------------------------- ACP and the rest

/// The probes' `clientCapabilities` (`AcpRegistryProviderAuth`, `probeAcpRegistryConfiguration`).
fn acp_probe_initialize(client_name: &str) -> Value {
    super::acp_flavor::initialize_params(
        json!({
            "fs": {"readTextFile": false, "writeTextFile": false},
            "terminal": false,
            "session": {"notices": {}, "compaction": {}},
            "auth": {"terminal": true},
            "elicitation": {"url": {}},
        }),
        json!({"name": client_name, "version": "0.0.0"}),
    )
}

/// `modelsFromDiscovery` for an agent's `models` state ("Default" when it lists none).
fn acp_discovered_models(setup: &Value) -> Vec<Value> {
    let current = setup["models"]["currentModelId"].as_str();
    let models: Vec<Value> = setup["models"]["availableModels"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|model| {
            let slug = model["modelId"].as_str()?;
            let mut entry = json!({"slug": slug, "name": model["name"].as_str().unwrap_or(slug),
                "isCustom": false});
            if Some(slug) == current {
                entry["isDefault"] = json!(true);
            }
            entry["capabilities"] = json!({"optionDescriptors": []});
            Some(entry)
        })
        .collect();
    if models.is_empty() {
        return vec![
            json!({"slug": "default", "name": "Default", "isCustom": false,
            "isDefault": true, "capabilities": {"optionDescriptors": []}}),
        ];
    }
    models
}

/// A local ACP Registry agent's status (`checkAcpRegistryProviderStatus`): the auth-method
/// discovery `initialize`, then a test session in the server's folder.
async fn probe_acp(config: &Value, cwd: &Path) -> Value {
    let command = str_field(config, "commandPath").unwrap_or_default();
    let args: Vec<String> = config["commandArgs"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|arg| arg.as_str().map(str::to_owned))
        .collect();
    let Ok((auth_client, _inbound)) = AcpClient::spawn(command, &args, cwd) else {
        return json!({"installed": false, "version": null, "status": "error",
            "auth": {"status": "unknown", "canLogout": false},
            "setup": {"canInstall": false, "canAuthenticate": false},
            "message": format!("{command} could not be started.")});
    };
    let _ = auth_client
        .request("initialize", acp_probe_initialize("t3-code-provider-auth"))
        .await;
    auth_client.kill().await;
    let Ok((client, _inbound)) = AcpClient::spawn(command, &args, cwd) else {
        return json!({"installed": false, "version": null, "status": "error",
            "auth": {"status": "unknown", "canLogout": false},
            "setup": {"canInstall": false, "canAuthenticate": false},
            "message": format!("{command} could not be started.")});
    };
    let result = async {
        let initialize = client
            .request("initialize", acp_probe_initialize("t3-code-provider-test"))
            .await?;
        let session = client
            .request(
                "session/new",
                json!({"cwd": cwd.display().to_string(), "mcpServers": []}),
            )
            .await;
        Ok::<_, super::acp::AcpError>((initialize, session))
    }
    .await;
    client.kill().await;
    match result {
        Ok((initialize, Ok(session))) => {
            let capabilities = &initialize["agentCapabilities"];
            let session_capabilities = &capabilities["sessionCapabilities"];
            let auth_methods = initialize["authMethods"].as_array().map_or(0, Vec::len);
            let version = initialize["agentInfo"]["version"]
                .as_str()
                .map(str::trim)
                .filter(|v| !v.is_empty());
            json!({
                "installed": true,
                "version": version,
                "status": "ready",
                "auth": {"status": "unknown", "canLogout": !capabilities["auth"]["logout"].is_null()},
                "setup": {"canInstall": false, "canAuthenticate": auth_methods > 0},
                "models": acp_discovered_models(&session),
                "nativeSessions": {
                    "canList": !session_capabilities["list"].is_null(),
                    "canLoad": capabilities["loadSession"] == true,
                    "canResume": !session_capabilities["resume"].is_null(),
                    "canDelete": !session_capabilities["delete"].is_null(),
                },
                "configurableProviders": !capabilities["providers"].is_null(),
                "slashCommands": [],
                "skills": [],
            })
        }
        Ok((initialize, Err(error))) => {
            let message = error.to_string();
            let auth = matches!(error, super::acp::AcpError::Rpc { code: -32000, .. })
                || ["authenticat", "credential", "login", "log in", "log-in"]
                    .iter()
                    .any(|word| message.to_lowercase().contains(word));
            let methods = initialize["authMethods"].as_array().map_or(0, Vec::len);
            json!({"installed": true, "version": initialize["agentInfo"]["version"], "status": "warning",
                "auth": {"status": if auth { "unauthenticated" } else { "unknown" }, "canLogout": false},
                "setup": {"canInstall": false, "canAuthenticate": methods > 0},
                "models": acp_discovered_models(&Value::Null),
                "slashCommands": [], "skills": [],
                "message": if auth { "The ACP agent could not complete authentication." }
                    else { "The ACP agent could not create a test session." }})
        }
        Err(_) => json!({"installed": true, "version": null, "status": "warning",
            "auth": {"status": "unknown", "canLogout": false},
            "setup": {"canInstall": false, "canAuthenticate": false},
            "models": acp_discovered_models(&Value::Null),
            "slashCommands": [], "skills": [],
            "message": "The ACP agent could not create a test session."}),
    }
}

fn default_binary(driver: &str) -> Option<&'static str> {
    Some(match driver {
        "fx" => "fx",
        "muse" => "muse",
        "kiro" => "kiro-cli",
        "pi" => "pi",
        "opencode" => "opencode",
        "cursor" => "cursor-agent",
        "antigravity" => "agy",
        _ => return None,
    })
}

/// Drivers this server cannot run yet: install state only, never ready.
async fn probe_binary_only(driver: &str, config: &Value, cwd: &Path) -> Value {
    let name = str_field(config, "displayName")
        .unwrap_or(driver)
        .to_owned();
    let binary = str_field(config, "binaryPath")
        .filter(|path| !path.trim().is_empty())
        .map(str::to_owned)
        .or_else(|| default_binary(driver).map(str::to_owned));
    let unsupported = format!("This T3 Code server cannot run {name} sessions yet.");
    let Some(binary) = binary else {
        return json!({"installed": false, "version": null, "status": "warning",
            "auth": {"status": "unknown"}, "message": unsupported});
    };
    match run_version(&binary, cwd).await {
        Ok((_, version)) => json!({"installed": true, "version": version, "status": "warning",
            "auth": {"status": "unknown"}, "message": unsupported}),
        Err(_) => json!({"installed": false, "version": null, "status": "warning",
            "auth": {"status": "unknown"},
            "message": format!("`{binary}` was not found on PATH. {unsupported}")}),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn version_ranges_match_the_manifest_policy() {
        assert!(in_range("0.174.0", ">=0.156.0"));
        assert!(!in_range("0.150.0", ">=0.156.0"));
        assert!(in_range("0.150.0", ">=0.149.0 <0.156.0"));
        assert_eq!(
            parse_version("2.1.337 (Claude Code)").as_deref(),
            Some("2.1.337")
        );
        assert_eq!(
            parse_version("codex-cli 0.174.0").as_deref(),
            Some("0.174.0")
        );
    }

    #[test]
    fn codex_models_map_like_the_ts_probe() {
        let caps = codex_model_capabilities(&json!({
            "model": "gpt-6-luna",
            "defaultReasoningEffort": "medium",
            "supportedReasoningEfforts": [{"reasoningEffort": "low"}, {"reasoningEffort": "medium"}],
            "availableAccessPrograms": {"cyber": ["standard"]},
        }));
        assert_eq!(
            caps,
            json!({"optionDescriptors": [
                {"id": "reasoningEffort", "label": "Reasoning", "type": "select",
                 "options": [{"id": "low", "label": "Low"}, {"id": "medium", "label": "Medium", "isDefault": true}],
                 "currentValue": "medium"},
                {"id": "cyberAccessProgram", "label": "Cyber Access", "type": "select",
                 "options": [{"id": "standard", "label": "Standard", "isDefault": true}],
                 "currentValue": "standard"}
            ]})
        );
    }

    #[test]
    fn claude_catalog_splits_ultracode() {
        let models = claude_catalog_models(Some("2.1.337"));
        let opus = models
            .iter()
            .find(|m| m["slug"] == "claude-opus-5-5")
            .unwrap();
        assert_eq!(opus["isDefault"], true);
        let descriptors = opus["capabilities"]["optionDescriptors"]
            .as_array()
            .unwrap();
        assert_eq!(descriptors[1]["id"], "ultracode");
        assert!(
            !descriptors[0]["options"]
                .as_array()
                .unwrap()
                .iter()
                .any(|o| o["id"] == "ultracode")
        );
    }
}
