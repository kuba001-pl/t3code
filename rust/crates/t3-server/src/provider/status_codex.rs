//! Codex's provider status: the account, models, skills and usage its app-server reports
//! (`apps/server/src/provider/CodexProvider.ts`).

use std::collections::HashMap;
use std::future::Future;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{Map, Value, json};
use tokio::process::Command;
use tokio::sync::OnceCell;
use tokio::time::Instant;

use super::acp::{AcpClient, AcpError};
use super::codex_launch::{Launch, launch};
use super::status::{PROBE_ENV, probe_limit, run_version, sorted_windows};
use super::workspace_snapshots::SCAN_TIMEOUT;
use super::{codex, codex_failure, lock, model_manifest};
use crate::time::now_iso;

/// `CODEX_AUTH_PROBE_TIMEOUT_MS`.
const TIMEOUT: Duration = Duration::from_secs(20);
const VERSION_TIMEOUT: Duration = Duration::from_secs(4);
/// Optional discovery ends this long before the check does, so it cannot discard the account.
const DISCOVERY_MARGIN: Duration = Duration::from_millis(250);
const CONFIG_TIMEOUT: Duration = Duration::from_secs(3);
const CATALOG_REFRESH_TIMEOUT: Duration = Duration::from_secs(3);
const CATALOG_REFRESH_POLL: Duration = Duration::from_millis(100);
const STARTUP_WORK_GRACE: Duration = Duration::from_secs(60);
const KILL_GRACE: Duration = Duration::from_secs(2);
const HELPER_IDLE: Duration = Duration::from_secs(30);
/// `PREFERRED_DEFAULT_CODEX_MODELS`.
const PREFERRED_MODELS: [&str; 4] = [
    "gpt-6.3-astra",
    "gpt-6-astra",
    "gpt-5.6-sol",
    "gpt-5.6-terra",
];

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
pub(super) fn model_capabilities(model: &Value) -> Value {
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

fn parse_models(page: &Value) -> impl Iterator<Item = Value> {
    let listed = page["data"].as_array().into_iter().flatten();
    listed.map(|model| {
        let mut entry =
            json!({"slug": model["model"], "name": model["displayName"], "isCustom": false});
        if model["isDefault"] == true {
            entry["isDefault"] = json!(true);
        }
        let inputs = model["inputModalities"].as_array();
        if inputs.is_some_and(|inputs| inputs.iter().any(|input| input == "audio")) {
            entry["supportsAudioInput"] = json!(true);
        }
        entry["capabilities"] = model_capabilities(model);
        entry
    })
}

/// `applyPreferredCodexDefaultModel`.
fn apply_preferred_default(models: &mut [Value]) {
    let preferred = PREFERRED_MODELS.iter().find_map(|wanted| {
        models.iter().position(|model| {
            let slug = model["slug"].as_str().unwrap_or_default();
            model["isCustom"] != true && model_manifest::codex_family(slug) == *wanted
        })
    });
    let Some(preferred) = preferred else {
        return;
    };
    for (index, model) in models.iter_mut().enumerate() {
        if index == preferred {
            model["isDefault"] = json!(true);
        } else if let Some(model) = model.as_object_mut() {
            model.remove("isDefault");
        }
    }
}

fn descriptors_mut(model: &mut Value) -> Option<&mut Vec<Value>> {
    model
        .pointer_mut("/capabilities/optionDescriptors")?
        .as_array_mut()
}

/// `withConfiguredSelectDefault`.
fn set_select_default(models: &mut [Value], id: &str, pick: impl Fn(&[Value]) -> Option<Value>) {
    let descriptors = models.iter_mut().filter_map(descriptors_mut).flatten();
    for descriptor in descriptors.filter(|descriptor| descriptor["id"] == id) {
        let Some(options) = descriptor["options"].as_array_mut() else {
            continue;
        };
        let Some(value) = pick(options) else {
            continue;
        };
        for option in options.iter_mut().filter_map(Value::as_object_mut) {
            option.remove("isDefault");
            if option.get("id") == Some(&value) {
                option.insert("isDefault".into(), json!(true));
            }
        }
        descriptor["currentValue"] = value;
    }
}

/// `applyConfiguredCodexServiceTier`.
fn apply_service_tier(models: &mut [Value], tier: Option<&str>) {
    let Some(tier) = tier.filter(|tier| !tier.is_empty()) else {
        return;
    };
    set_select_default(models, "serviceTier", |options| {
        let mut ids = options.iter().map(|option| &option["id"]);
        ids.find(|id| **id == tier || (tier == "fast" && **id == "priority"))
            .cloned()
    });
}

/// `applyConfiguredCodexCyberAccess`: without a descriptor no turn sends a program, and without
/// a default only an explicit choice goes.
fn apply_cyber_access(models: &mut [Value], account: &Value, config: Option<&Value>) {
    const PROGRAM: &str = "cyberAccessProgram";
    let unavailable = account["account"]["type"] == "apiKey"
        && config.is_none_or(|config| config["features"]["api_key_cyber_access_programs"] == false);
    for model in models.iter_mut() {
        let dropped = unavailable || model["isCustom"] == true;
        let Some(descriptors) = descriptors_mut(model) else {
            continue;
        };
        if dropped {
            descriptors.retain(|descriptor| descriptor["id"] != PROGRAM);
        } else if config.is_none() {
            for descriptor in descriptors.iter_mut().filter(|d| d["id"] == PROGRAM) {
                let options = descriptor["options"].as_array_mut().into_iter().flatten();
                for option in options.filter_map(Value::as_object_mut) {
                    option.remove("isDefault");
                }
                if let Some(descriptor) = descriptor.as_object_mut() {
                    descriptor.remove("currentValue");
                }
            }
        }
    }
    if config.is_some_and(|config| config["daybreak"] == true) {
        set_select_default(models, PROGRAM, |options| {
            let offered = |program: &&str| options.iter().any(|option| option["id"] == **program);
            ["daybreakBlue", "daybreakRed"]
                .into_iter()
                .find(offered)
                .map(|program| json!(program))
        });
    }
}

/// `codexRouteBaseUrl`: `Some(None)` is Codex's own OpenAI route, `None` one that cannot be read.
fn route(config: &Value) -> Option<Option<&str>> {
    let text = |value: &'_ Value| value.is_null() || value.is_string();
    if !text(&config["model_provider"]) || !text(&config["openai_base_url"]) {
        return None;
    }
    let id = config["model_provider"].as_str().unwrap_or("openai");
    if id == "openai" {
        return Some(
            config["openai_base_url"]
                .as_str()
                .filter(|url| !url.is_empty()),
        );
    }
    let provider = config["model_providers"].get(id)?;
    Some(provider["base_url"].as_str())
}

/// `routesToNativeOpenai`.
fn is_native_route(config: &Value) -> bool {
    match route(config) {
        None => false,
        Some(None) => true,
        Some(Some(url)) => url::Url::parse(url).is_ok_and(|url| {
            url.scheme() == "https"
                && matches!(url.host_str(), Some("api.openai.com" | "chatgpt.com"))
        }),
    }
}

/// `codexCustomEndpoint`.
fn custom_endpoint(config: &Value) -> Option<String> {
    let url = url::Url::parse(route(config)??).ok()?;
    let is_custom = matches!(url.scheme(), "http" | "https") && !is_native_route(config);
    is_custom.then(|| url.origin().ascii_serialization())
}

/// `codexRoutesSpendNativeQuota`: a stored login does not mean this traffic spends its quota.
fn spends_native_quota(account: &Value, config: &Value) -> bool {
    account["requiresOpenaiAuth"] == true
        && account["account"]["type"] != "apiKey"
        && is_native_route(config)
}

/// `codexAccountAuthLabel`: `account/read` takes the plan from the cached token, the usage read
/// asks the backend.
fn auth_label(account: &Value, usage: Option<&Value>) -> Option<&'static str> {
    match account["type"].as_str()? {
        "apiKey" => Some("OpenAI API Key"),
        "amazonBedrock" => Some("Amazon Bedrock"),
        "gcp" => Some("Google Cloud Vertex AI"),
        "chatgpt" => usage
            .and_then(|usage| usage["rateLimits"]["planType"].as_str())
            .filter(|plan| *plan != "unknown")
            .and_then(|plan| plan_label(Some(plan)))
            .or_else(|| plan_label(account["planType"].as_str())),
        _ => None,
    }
}

fn unavailable(checked_at: &str, reason: &str, message: Option<&str>) -> Value {
    let mut unavailable = json!({"reason": reason});
    if let Some(message) = message {
        unavailable["message"] = json!(message);
    }
    json!({"checkedAt": checked_at, "windows": [], "unavailable": unavailable})
}

/// `codexRateLimitsToLimits`.
fn usage_limits(checked_at: &str, read: &Value) -> Value {
    let own = &read["rateLimitsByLimitId"]["codex"];
    let limits = if own.is_null() {
        &read["rateLimits"]
    } else {
        own
    };
    let windows = sorted_windows(codex_failure::usage_windows(limits));
    let mut usage = json!({"checkedAt": checked_at, "windows": windows});
    if let Some(credits) = reset_credits(&read["rateLimitResetCredits"]) {
        usage["resetCredits"] = credits;
    }
    usage
}

fn workspace_id(read: &Value) -> Option<&str> {
    read["accountId"]
        .as_str()
        .map(str::trim)
        .filter(|id| !id.is_empty())
}

const NO_USAGE_ANSWER: &str = "Codex did not answer the usage request.";

/// `codexRateLimitsFailureMessage`.
fn usage_failure(error: &AcpError) -> String {
    match error {
        AcpError::Rpc { code, .. } => format!("Codex could not read usage (JSON-RPC {code})."),
        AcpError::Spawn(_) => "Codex could not be started to read usage.".to_owned(),
        AcpError::Closed | AcpError::SignInRequired => {
            "Codex exited before it could report usage.".to_owned()
        }
    }
}

/// `withCodexDiscoveryDeadline`: `None` once the time is over.
async fn within<T>(
    deadline: Instant,
    limit: Option<Duration>,
    work: impl Future<Output = Result<T, AcpError>>,
) -> Result<Option<T>, AcpError> {
    let end = limit.map_or(deadline, |limit| deadline.min(Instant::now() + limit));
    match tokio::time::timeout_at(end, work).await {
        Ok(done) => done.map(Some),
        Err(_) => Ok(None),
    }
}

async fn read_usage(client: &AcpClient, deadline: Instant) -> Result<Value, String> {
    let request = client.request("account/rateLimits/read", Value::Null);
    match within(deadline, None, request).await {
        Ok(Some(read)) => Ok(read),
        Ok(None) => Err(NO_USAGE_ANSWER.to_owned()),
        Err(error) => Err(usage_failure(&error)),
    }
}

/// `config/read` without the config of the server's own folder; `None` when it could not be read.
async fn read_config(client: &AcpClient, deadline: Instant) -> Option<Value> {
    let request = client.request("config/read", json!({"includeLayers": false}));
    let read = within(deadline, Some(CONFIG_TIMEOUT), request).await;
    read.ok()?.map(|mut read| read["config"].take())
}

async fn list_models(client: &AcpClient) -> Result<Vec<Value>, AcpError> {
    let mut models = Vec::new();
    let mut params = json!({});
    loop {
        let page = client.request("model/list", params).await?;
        models.extend(parse_models(&page));
        match page["nextCursor"]
            .as_str()
            .filter(|cursor| !cursor.is_empty())
        {
            Some(cursor) => params = json!({"cursor": cursor}),
            None => return Ok(models),
        }
    }
}

/// `requestCodexChatGptModels`: every Codex client shares the cached catalogue, which the backend
/// tailors to the client that fetched it. This app-server fetches its own at startup, so the
/// models are listed again once that has landed.
async fn list_chatgpt_models(
    client: &AcpClient,
    codex_home: &Path,
    spawned_ms: i64,
    deadline: Instant,
) -> Result<Option<Vec<Value>>, AcpError> {
    let Some(models) = within(deadline, None, list_models(client)).await? else {
        return Ok(None);
    };
    let cache = codex_home.join("models_cache.json");
    let is_refreshed = || {
        let stamp = std::fs::read(&cache).ok();
        stamp
            .and_then(|text| serde_json::from_slice::<Value>(&text).ok())
            .and_then(|cache| crate::time::parse_iso(cache["fetched_at"].as_str()?))
            .is_some_and(|fetched| fetched >= spawned_ms)
    };
    let refreshed = async {
        while !is_refreshed() {
            tokio::time::sleep(CATALOG_REFRESH_POLL).await;
        }
        Ok(())
    };
    let refreshed = within(deadline, Some(CATALOG_REFRESH_TIMEOUT), refreshed).await?;
    if refreshed.is_none() {
        return Ok(Some(models));
    }
    let again = within(deadline, None, list_models(client)).await?;
    Ok(Some(again.unwrap_or(models)))
}

struct Report {
    account: Value,
    version: Option<String>,
    /// `None` when Codex did not list them in time.
    models: Option<Vec<Value>>,
    skills: Vec<Value>,
    config: Option<Value>,
    /// `None` when this traffic does not spend the login's quota.
    usage: Option<Result<Value, String>>,
}

/// `probeCodexAppServerProvider` after the handshake.
async fn read_report(
    client: &AcpClient,
    initialize: &Value,
    cwd: &Path,
    spawned_ms: i64,
    deadline: Instant,
    managed: bool,
) -> Result<Report, AcpError> {
    let version = initialize["userAgent"]
        .as_str()
        .and_then(|agent| agent.split_once('/'))
        .and_then(|(_, rest)| rest.split_whitespace().next())
        .map(str::to_owned);
    let account = client.request("account/read", json!({})).await?;
    if account["account"].is_null() && account["requiresOpenaiAuth"] == true {
        return Ok(Report {
            account,
            version,
            models: Some(Vec::new()),
            skills: Vec::new(),
            config: None,
            usage: None,
        });
    }
    let cwd = cwd.display().to_string();
    let skills = client.request("skills/list", json!({"cwds": [cwd]}));
    let models = async {
        if account["account"]["type"] == "chatgpt" {
            let home = Path::new(initialize["codexHome"].as_str().unwrap_or_default());
            list_chatgpt_models(client, home, spawned_ms, deadline).await
        } else {
            within(deadline, None, list_models(client)).await
        }
    };
    let config = async {
        let config = read_config(client, deadline).await;
        let native = !managed
            && config
                .as_ref()
                .is_some_and(|config| spends_native_quota(&account, config));
        let usage = if native {
            Some(read_usage(client, deadline).await)
        } else {
            None
        };
        Ok((config, usage))
    };
    let (skills, models, (config, usage)) =
        tokio::try_join!(within(deadline, None, skills), models, config)?;
    Ok(Report {
        version,
        models,
        skills: skills.map_or_else(Vec::new, |skills| parse_skills(&skills, &cwd)),
        config,
        usage,
        account,
    })
}

/// The snapshot fields a report gives (`checkCodexProviderStatus`).
fn describe(report: Report, instance: &Value, managed: bool) -> Value {
    let checked_at = now_iso();
    let account = &report.account["account"];
    let signed_out = !managed && account.is_null() && report.account["requiresOpenaiAuth"] == true;
    let read = report.usage.as_ref().and_then(|usage| usage.as_ref().ok());
    let mut message = None;
    let mut auth = json!({"status": "unauthenticated"});
    if signed_out {
        let home = super::codex_home::Layout::of(instance)
            .effective
            .map(|home| {
                let path = json!(home.to_string_lossy());
                format!(" with CODEX_HOME set to {path}")
            });
        message = Some(format!(
            "Codex CLI is not signed in. Sign in from Codex's provider settings, or run `codex login`{}.",
            home.unwrap_or_default()
        ));
    } else {
        let status = if account.is_null() {
            "unknown"
        } else {
            "authenticated"
        };
        auth["status"] = json!(status);
        let email = account["email"].as_str();
        let email = email.filter(|email| account["type"] == "chatgpt" && !email.is_empty());
        for (key, value) in [
            ("type", account["type"].as_str()),
            ("label", auth_label(account, read)),
            ("email", email),
            ("workspaceId", read.and_then(workspace_id)),
        ] {
            if let Some(value) = value {
                auth[key] = json!(value);
            }
        }
    }
    let usage = match &report.usage {
        None if !signed_out => unavailable(&checked_at, "unsupported", None),
        None => unavailable(&checked_at, "probeFailed", message.as_deref()),
        Some(Err(failure)) => unavailable(&checked_at, "probeFailed", Some(failure)),
        Some(Ok(read)) => usage_limits(&checked_at, read),
    };
    if let Some(endpoint) = report.config.as_ref().and_then(custom_endpoint) {
        auth["endpoint"] = json!(endpoint);
    }
    let listed = report.models.is_some();
    let status = match (listed, signed_out) {
        (false, _) => "warning",
        (true, true) => "error",
        (true, false) => "ready",
    };
    if !listed {
        message = Some("Codex did not return its model catalog in time.".to_owned());
    }
    let mut models = with_custom(report.models.unwrap_or_default(), &instance["config"]);
    apply_preferred_default(&mut models);
    let tier = report.config.as_ref();
    apply_service_tier(&mut models, tier.and_then(|c| c["service_tier"].as_str()));
    apply_cyber_access(&mut models, &report.account, report.config.as_ref());
    let mut fields = json!({"installed": true, "version": report.version, "status": status,
        "auth": auth, "models": models, "skills": report.skills,
        "slashCommands": slash_commands(), "usageLimits": usage});
    if let Some(message) = message {
        fields["message"] = json!(message);
    }
    fields
}

/// `appendCustomCodexModels`: a model the user added borrows the first listed one's options.
pub(super) fn with_custom(models: Vec<Value>, config: &Value) -> Vec<Value> {
    let mut known = models.iter().map(|model| &model["capabilities"]);
    let borrowed = known.find(|capabilities| !capabilities.is_null()).cloned();
    super::status_cursor::models_with_custom(models, config, &borrowed.unwrap_or_default())
}

/// The environment of a check (`providerProbeEnvironment`).
fn probe_launch(instance: &Value) -> Launch {
    let mut launch = launch(instance);
    let (name, value) = PROBE_ENV;
    launch.env.push((name.to_owned(), value.to_owned()));
    launch
}

pub(super) async fn initialize(client: &AcpClient) -> Result<Value, AcpError> {
    let params = codex::initialize_params(false);
    let initialize = client.request("initialize", params).await?;
    client.notify("initialized", Value::Null).await?;
    Ok(initialize)
}

/// `stopCodexAfterStartupWork`: Codex fetches plugin marketplaces with git at launch and does not
/// wait for it when it exits, which would strand an ssh in a request to the user's agent.
async fn stop_after_startup_work(client: Arc<AcpClient>) {
    let Some(leader) = client.process_id().await.map(|id| id.to_string()) else {
        return;
    };
    let work = async {
        loop {
            let group = Command::new("pgrep").args(["-g", &leader]).output().await;
            let group = group.map(|group| String::from_utf8_lossy(&group.stdout).into_owned());
            let is_busy = group.is_ok_and(|group| {
                let mut members = group.lines().map(str::trim);
                members.any(|member| !member.is_empty() && member != leader)
            });
            if !is_busy {
                return;
            }
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
    };
    let _ = tokio::time::timeout(STARTUP_WORK_GRACE, work).await;
    client.shutdown(KILL_GRACE).await;
}

/// `checkCodexProviderStatus`: the machine-wide status of an instance.
pub(super) async fn probe(instance: &Value, cwd: &Path) -> Value {
    probe_as(instance, cwd, false).await
}

/// The same for a managed Codex, whose account is T3's and not Codex's.
pub(super) async fn probe_managed(instance: &Value, cwd: &Path) -> Value {
    probe_as(instance, cwd, true).await
}

async fn probe_as(instance: &Value, cwd: &Path, managed: bool) -> Value {
    let launch = probe_launch(instance);
    let failed = |installed: bool, version: Option<String>, message: String| {
        json!({"installed": installed, "version": version, "status": "error",
            "auth": {"status": "unknown"}, "message": message,
            "models": with_custom(Vec::new(), &instance["config"]), "skills": [],
            "slashCommands": slash_commands()})
    };
    let (started, spawned_ms) = (Instant::now(), crate::time::now_ms());
    let Ok((client, _inbound)) = launch.spawn(cwd, "codex probe", None).await else {
        let binary = &launch.binary;
        let hint = if binary == "codex" {
            "Installing ChatGPT or Codex desktop may not add codex to PATH."
        } else {
            "Make sure the configured executable exists and can be run."
        };
        let message = format!(
            "Could not start Codex CLI (`{binary}`). Check Settings → Providers → Codex → Binary path on the server. {hint}"
        );
        return failed(false, None, message);
    };
    let mut opened = false;
    let limit = probe_limit(&launch.env, "CODEX", TIMEOUT);
    let read = async {
        let initialize = initialize(&client).await?;
        opened = true;
        let deadline = started + limit - DISCOVERY_MARGIN;
        read_report(&client, &initialize, cwd, spawned_ms, deadline, managed).await
    };
    let read = tokio::time::timeout_at(started + limit, read).await;
    let exit = client.exit_status();
    if opened {
        tokio::spawn(stop_after_startup_work(client));
    } else {
        client.shutdown(KILL_GRACE).await;
    }
    let error = match read {
        Ok(Ok(report)) => return describe(report, instance, managed),
        Err(_) => {
            let message = "Timed out while checking Codex app-server provider status.";
            return failed(true, None, message.into());
        }
        Ok(Err(error)) => error,
    };
    let detail = match error {
        AcpError::Rpc { message, .. } => message,
        _ => format!("Codex App Server process exited{exit}"),
    };
    // An old CLI can exit before `initialize` reports the version its advice needs.
    let version = cli_version(&launch.binary, cwd, &launch.env).await;
    let version = version
        .ok()
        .and_then(|(ok, version)| version.filter(|_| ok));
    let message = format!("Codex app-server provider probe failed: {detail}.");
    failed(true, version, message)
}

/// `makeCodexAppServerHelper`: one warm app-server per instance for folder scans and usage reads,
/// stopped once it was idle for a while.
#[derive(Default)]
pub(super) struct Helpers(Mutex<HashMap<String, Arc<Helper>>>);

struct Helper {
    launch: Launch,
    client: OnceCell<Arc<AcpClient>>,
    uses: AtomicU64,
}

impl Drop for Helper {
    fn drop(&mut self) {
        if let (Some(client), Ok(runtime)) =
            (self.client.take(), tokio::runtime::Handle::try_current())
        {
            runtime.spawn(async move { client.shutdown(KILL_GRACE).await });
        }
    }
}

/// One use of a helper. Dropped before it is `done`, the helper is not offered again.
struct Lease<'a> {
    helpers: &'a Arc<Helpers>,
    instance_id: &'a str,
    helper: Arc<Helper>,
    done: bool,
}

impl Drop for Lease<'_> {
    fn drop(&mut self) {
        if !self.done {
            self.helpers.retire(self.instance_id, &self.helper);
            return;
        }
        let uses = self.helper.uses.fetch_add(1, Ordering::Relaxed) + 1;
        let helper = Arc::downgrade(&self.helper);
        let (helpers, instance_id) = (self.helpers.clone(), self.instance_id.to_owned());
        tokio::spawn(async move {
            tokio::time::sleep(HELPER_IDLE).await;
            if let Some(helper) = helper.upgrade()
                && helper.uses.load(Ordering::Relaxed) == uses
            {
                helpers.retire(&instance_id, &helper);
            }
        });
    }
}

impl Helpers {
    /// Drops an instance's helper: its credentials or its binary changed.
    pub fn forget(&self, instance_id: &str) {
        lock(&self.0).remove(instance_id);
    }

    fn retire(&self, instance_id: &str, helper: &Arc<Helper>) {
        let mut helpers = lock(&self.0);
        if helpers
            .get(instance_id)
            .is_some_and(|held| Arc::ptr_eq(held, helper))
        {
            helpers.remove(instance_id);
        }
    }

    fn lease<'a>(self: &'a Arc<Self>, instance_id: &'a str, launch: &Launch) -> Lease<'a> {
        let mut helpers = lock(&self.0);
        let held = helpers.get(instance_id);
        let helper = held.filter(|held| held.launch == *launch).cloned();
        let helper = helper.unwrap_or_else(|| {
            Arc::new(Helper {
                launch: launch.clone(),
                client: OnceCell::new(),
                uses: AtomicU64::new(0),
            })
        });
        helpers.insert(instance_id.to_owned(), helper.clone());
        Lease {
            helpers: self,
            instance_id,
            helper,
            done: false,
        }
    }

    /// Runs `work` on the instance's helper, once more on a new one when the first fails.
    async fn run<T, W: Future<Output = Result<T, AcpError>>>(
        self: &Arc<Self>,
        instance_id: &str,
        instance: &Value,
        work: impl Fn(Arc<AcpClient>) -> W,
    ) -> Result<T, AcpError> {
        let launch = probe_launch(instance);
        let once = || async {
            let mut lease = self.lease(instance_id, &launch);
            let open = || async {
                let cwd = std::env::current_dir().map_err(AcpError::Spawn)?;
                let (client, _) = launch.spawn(&cwd, "codex helper", None).await?;
                initialize(&client).await?;
                Ok(client)
            };
            let client = lease.helper.client.get_or_try_init(open).await?.clone();
            let done = work(client).await?;
            lease.done = true;
            Ok(done)
        };
        match once().await {
            Ok(done) => Ok(done),
            Err(_) => once().await,
        }
    }
}

/// `probeCodexCliVersion`.
pub(super) async fn cli_version(
    binary: &str,
    cwd: &Path,
    env: &[(String, String)],
) -> Result<(bool, Option<String>), std::io::Error> {
    run_version(
        binary,
        cwd,
        env,
        probe_limit(env, "CODEX", VERSION_TIMEOUT),
    )
    .await
}

fn scan_limit(instance: &Value) -> Duration {
    probe_limit(
        &super::acp_flavor::instance_env(instance),
        "CODEX",
        SCAN_TIMEOUT,
    )
}

/// `makeCodexSkillsProbe`: the skills Codex offers in `cwd`; `None` when it did not answer.
pub(super) async fn scan(
    helpers: &Arc<Helpers>,
    instance_id: &str,
    instance: &Value,
    cwd: &Path,
) -> Option<Vec<Value>> {
    let cwd = cwd.display().to_string();
    let params = json!({"cwds": [cwd], "forceReload": true});
    let read = helpers.run(instance_id, instance, |client| {
        let params = params.clone();
        async move { client.request("skills/list", params).await }
    });
    let limit = scan_limit(instance);
    let listed = tokio::time::timeout(limit, read).await.ok()?.ok()?;
    Some(parse_skills(&listed, &cwd))
}

/// `probeCodexSkillsForCwd`: the same on a process of its own.
pub(super) async fn scan_once(instance: &Value, cwd: &Path) -> Option<Vec<Value>> {
    let read = async {
        let (client, _inbound) = probe_launch(instance).spawn(cwd, "codex skills", None).await?;
        let listed = async {
            initialize(&client).await?;
            let params = json!({"cwds": [cwd.display().to_string()]});
            client.request("skills/list", params).await
        };
        let listed = tokio::time::timeout(scan_limit(instance), listed).await;
        tokio::spawn(async move { client.shutdown(KILL_GRACE).await });
        listed.unwrap_or(Err(AcpError::Closed))
    };
    let listed = read.await.ok()?;
    Some(parse_skills(&listed, &cwd.display().to_string()))
}

/// `probeCodexUsageLimits`: only the usage, and the account it belongs to. `None` when signed out.
pub(super) async fn probe_usage(
    helpers: &Arc<Helpers>,
    instance_id: &str,
    instance: &Value,
) -> Option<(Value, Map<String, Value>)> {
    let checked_at = now_iso();
    let started = Instant::now();
    let env = super::acp_flavor::instance_env(instance);
    let limit = probe_limit(&env, "CODEX", TIMEOUT);
    let deadline = started + limit - DISCOVERY_MARGIN;
    let read = helpers.run(instance_id, instance, |client| async move {
        let account = client.request("account/read", json!({}));
        let (account, config) = tokio::join!(account, read_config(&client, deadline));
        let account = account?;
        let native = config
            .as_ref()
            .is_some_and(|config| spends_native_quota(&account, config));
        let usage = if native {
            Some(read_usage(&client, deadline).await)
        } else {
            None
        };
        Ok((account, config.is_some(), usage))
    });
    let failed = |message: &str| unavailable(&checked_at, "probeFailed", Some(message));
    let mut auth = Map::new();
    let (account, has_config, usage) = match tokio::time::timeout_at(started + limit, read).await
    {
        Ok(Ok(read)) => read,
        Ok(Err(error)) => return Some((failed(&usage_failure(&error)), auth)),
        Err(_) => return Some((failed(NO_USAGE_ANSWER), auth)),
    };
    let account_info = &account["account"];
    if account_info.is_null() && account["requiresOpenaiAuth"] == true {
        return None;
    }
    if account_info["type"] == "chatgpt"
        && let Some(email) = account_info["email"]
            .as_str()
            .filter(|email| !email.is_empty())
    {
        auth.insert("email".into(), json!(email));
    }
    let usage = match usage {
        None if has_config => unavailable(&checked_at, "unsupported", None),
        None => failed("Codex did not answer the config request."),
        Some(Err(failure)) => failed(&failure),
        Some(Ok(read)) => {
            if let Some(workspace) = workspace_id(&read) {
                auth.insert("workspaceId".into(), json!(workspace));
            }
            if let Some(label) = auth_label(account_info, Some(&read)) {
                auth.insert("label".into(), json!(label));
            }
            usage_limits(&checked_at, &read)
        }
    };
    Some((usage, auth))
}

/// `codexPlanLabel`.
fn plan_label(plan: Option<&str>) -> Option<&'static str> {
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

/// `codexResetCreditsToContract`.
fn reset_credits(summary: &Value) -> Option<Value> {
    let count = summary["availableCount"].as_i64()?;
    let next = summary["credits"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|credit| credit["status"] == "available")
        .filter_map(|credit| credit["expiresAt"].as_i64())
        .min();
    let mut credits = json!({"availableCount": count.max(0)});
    if let Some(next) = next.filter(|next| *next > 0) {
        credits["nextExpiresAt"] = json!(crate::time::format_iso(next * 1000));
    }
    Some(credits)
}

/// `parseCodexSkillsListResponse`.
fn parse_skills(response: &Value, cwd: &str) -> Vec<Value> {
    let entries = response["data"].as_array().map_or(&[][..], Vec::as_slice);
    let own = entries.iter().find(|entry| entry["cwd"] == cwd);
    let listed = match own {
        Some(entry) => std::slice::from_ref(entry),
        None => entries,
    };
    let skills = listed
        .iter()
        .flat_map(|entry| entry["skills"].as_array().into_iter().flatten());
    skills
        .map(|skill| {
            let mut entry = json!({"name": skill["name"], "path": skill["path"],
                "enabled": skill["enabled"]});
            let interface = &skill["interface"];
            let short = skill["shortDescription"]
                .as_str()
                .or(interface["shortDescription"].as_str());
            for (key, value) in [
                ("description", skill["description"].as_str()),
                ("scope", skill["scope"].as_str()),
                ("displayName", interface["displayName"].as_str()),
                ("shortDescription", short),
            ] {
                if let Some(value) = value.filter(|value| !value.is_empty()) {
                    entry[key] = json!(value);
                }
            }
            entry
        })
        .collect()
}

/// `CODEX_SLASH_COMMANDS`.
pub(super) fn slash_commands() -> Value {
    json!([
        {"name": "compact", "description": "Summarize the conversation and reduce context usage"},
        {"name": "goal", "description": "Set a goal Codex keeps working toward until it is done",
            "input": {"hint": "Objective, or pause, resume, clear"}},
        {"name": "feedback", "description": "Send this thread and Codex logs to OpenAI",
            "input": {"hint": "Describe the issue (optional)"}},
    ])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codex_models_map_like_the_ts_probe() {
        let caps = model_capabilities(&json!({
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
    fn only_the_native_route_spends_the_logins_quota() {
        let account = json!({"account": {"type": "chatgpt"}, "requiresOpenaiAuth": true});
        for (config, native, endpoint) in [
            (json!({}), true, None),
            (
                json!({"openai_base_url": "https://api.openai.com/v1"}),
                true,
                None,
            ),
            (
                json!({"openai_base_url": "http://127.0.0.1:8080/v1"}),
                false,
                Some("http://127.0.0.1:8080"),
            ),
            (
                json!({"model_provider": "corp", "model_providers": {"corp": {"base_url": "https://ai.corp/v1"}}}),
                false,
                Some("https://ai.corp"),
            ),
            (json!({"model_provider": "gone"}), false, None),
        ] {
            assert_eq!(spends_native_quota(&account, &config), native, "{config}");
            assert_eq!(custom_endpoint(&config).as_deref(), endpoint, "{config}");
        }
    }
}
