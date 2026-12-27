//! Claude's status check (`ClaudeProvider.ts`, `ClaudeDriver.ts`): a stream-json process that only
//! answers control requests tells the account, the models, the commands and the usage. A check
//! repeated within five minutes uses the last answer again; a usage refresh always asks.

use std::collections::HashMap;
use std::io::Write;
use std::path::Path;
use std::sync::{Arc, LazyLock, Mutex};
use std::time::Duration;

use serde_json::{Map, Value, json};
use tokio::time::Instant;

use super::status::{PROBE_ENV, continuation_group_key, probe_limit, run_version};
use super::stream_json::StreamJsonClient;
use super::workspace_snapshots::{Found, Models};
use super::{claude, claude_catalog, claude_usage, lock, reset_credits};
use crate::orchestration::str_field;
use crate::time::now_iso;

/// `CAPABILITIES_PROBE_TIMEOUT_MS`.
const VERSION_TIMEOUT: Duration = Duration::from_secs(20);
const ANSWER_TIMEOUT: Duration = Duration::from_secs(25);
/// Usage and settings have a deadline of their own, so a slow one costs only itself.
const STATUS_TIMEOUT: Duration = Duration::from_secs(4);
/// `CAPABILITIES_PROBE_TTL`.
const ANSWER_TTL: Duration = Duration::from_secs(5 * 60);

/// `readClaudeLaunchArgAuthEnv`: the key, token and endpoint of a machine-wide `--settings`
/// launch argument, which a turn applies. The rest could run code or change what the check starts.
fn launch_auth_env(launch: &claude::Launch) -> Map<String, Value> {
    let settings = launch.launch_args.machine_settings().unwrap_or_default();
    [
        "ANTHROPIC_API_KEY",
        "ANTHROPIC_AUTH_TOKEN",
        "ANTHROPIC_BASE_URL",
    ]
    .into_iter()
    .filter_map(|name| {
        let value = settings.get("env")?.get(name)?.as_str()?;
        Some((name.to_owned(), json!(value)))
    })
    .collect()
}

/// `readClaudeSettingsEnv`: the `env` of Claude's settings files, a later file winning.
fn settings_env(launch: &claude::Launch, cwd: &Path) -> Map<String, Value> {
    let config = super::claude_fork::config_dir(&launch.env);
    let files = [
        config.map(|dir| cwd.join(dir).join("settings.json")),
        Some(cwd.join(".claude/settings.json")),
        Some(cwd.join(".claude/settings.local.json")),
        Some(super::claude_modes::managed_settings()),
    ];
    let mut env = Map::new();
    for file in files.into_iter().flatten() {
        if let Some(Value::Object(own)) =
            super::claude_launch::read_json(&file).map(|mut settings| settings["env"].take())
        {
            env.extend(own);
        }
    }
    env
}

fn process_env(launch: &claude::Launch, name: &str) -> Option<String> {
    let own = launch.env.iter().rev().find(|(key, _)| key == name);
    own.map(|(_, value)| value.clone())
        .or_else(|| std::env::var(name).ok())
}

/// `claudeGatewayDiscoveryGraceMs`: with gateway model discovery on, Claude Code refreshes its
/// model cache after initialization, so the process stays for the discovery's own timeout.
fn discovery_grace(launch: &claude::Launch, cwd: &Path) -> Option<Duration> {
    let (own, files) = (launch_auth_env(launch), settings_env(launch, cwd));
    let value = |name: &str| {
        let listed = own.get(name).or_else(|| files.get(name));
        let text = |value: &Value| match value {
            Value::String(text) => text.clone(),
            other => other.to_string(),
        };
        let value = listed.map(text).or_else(|| process_env(launch, name));
        value.unwrap_or_default().trim().to_owned()
    };
    let enabled = value("CLAUDE_CODE_ENABLE_GATEWAY_MODEL_DISCOVERY").to_lowercase();
    if matches!(enabled.as_str(), "" | "0" | "false") || value("ANTHROPIC_BASE_URL").is_empty() {
        return None;
    }
    let configured = value("CLAUDE_CODE_GATEWAY_MODEL_DISCOVERY_TIMEOUT_MS").parse::<f64>();
    let configured = configured.ok().filter(|ms| ms.is_finite() && *ms > 0.0);
    Some(Duration::from_secs_f64(
        configured.unwrap_or(3_000.0) / 1_000.0,
    ))
}

/// A process that only answers control requests, and the settings file it reads.
struct Control {
    client: Arc<StreamJsonClient>,
    _settings: Option<tempfile::TempDir>,
}

fn control(launch: &claude::Launch, cwd: &Path) -> Option<Control> {
    let mut settings = json!({"disableAllHooks": true});
    let auth = launch_auth_env(launch);
    let mut file = None;
    let settings = if auth.is_empty() {
        settings.to_string()
    } else {
        // A private file keeps the launch credentials off the command line.
        settings["env"] = Value::Object(auth);
        let folder = tempfile::Builder::new()
            .prefix("t3-claude-probe-")
            .tempdir()
            .ok()?;
        let path = folder.path().join("settings.json");
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        options
            .open(&path)
            .ok()?
            .write_all(settings.to_string().as_bytes())
            .ok()?;
        file = Some(folder);
        path.to_string_lossy().into_owned()
    };
    let mut args = claude::stream_json_args();
    args.extend([
        "--setting-sources=user,project,local".to_owned(),
        "--strict-mcp-config".to_owned(),
        "--no-session-persistence".to_owned(),
        "--settings".to_owned(),
        settings,
    ]);
    let mut env = launch.env.clone();
    env.extend(
        [
            PROBE_ENV,
            // claude.ai MCP servers are discovered outside filesystem config.
            ("ENABLE_CLAUDEAI_MCP_SERVERS", "false"),
            ("CLAUDE_CODE_AUTO_CONNECT_IDE", "0"),
            ("CLAUDE_CODE_IDE_SKIP_AUTO_INSTALL", "1"),
            ("CLAUDE_AGENT_SDK_VERSION", claude::AGENT_SDK_VERSION),
            ("CLAUDE_CODE_SDK_READS_SESSION_STATE", "1"),
        ]
        .map(|(name, value)| (name.to_owned(), value.to_owned())),
    );
    let (client, _inbound) = StreamJsonClient::spawn(&launch.binary, &args, cwd, &env).ok()?;
    Some(Control {
        client,
        _settings: file,
    })
}

/// `ClaudeCapabilitiesProbe`.
#[derive(Clone)]
struct Answer {
    initialize: Value,
    settings: Option<Value>,
    /// The usage and when it was asked for.
    usage: Option<(Value, String)>,
    workspace: Option<String>,
}

impl Answer {
    fn account(&self, key: &str) -> Option<&str> {
        str_field(&self.initialize["account"], key)
    }
}

enum Unanswered {
    TimedOut(Duration),
    Failed,
}

/// `probeClaudeCapabilities`, without the settings when only the usage is wanted.
async fn ask(launch: &claude::Launch, cwd: &Path, usage_only: bool) -> Result<Answer, Unanswered> {
    let limit = probe_limit(&launch.env, "CLAUDE", ANSWER_TIMEOUT);
    let process = control(launch, cwd).ok_or(Unanswered::Failed)?;
    let client = process.client.clone();
    let initialize = client.control(json!({"subtype": "initialize", "systemPrompt": [""]}));
    let initialize = match tokio::time::timeout(limit, initialize).await {
        Ok(Ok(initialize)) => initialize,
        failed => {
            client.close().await;
            return Err(if failed.is_err() {
                Unanswered::TimedOut(limit)
            } else {
                Unanswered::Failed
            });
        }
    };
    let asked_at = now_iso();
    let status = async |request: Value| {
        let answer = tokio::time::timeout(STATUS_TIMEOUT, client.control(request)).await;
        answer.ok()?.ok()
    };
    let (usage, settings) = tokio::join!(
        status(json!({"subtype": "get_usage", "skip_behaviors": true})),
        async {
            if usage_only {
                return None;
            }
            status(json!({"subtype": "get_settings"})).await
        },
    );
    match discovery_grace(launch, cwd).filter(|_| !usage_only) {
        Some(grace) => {
            tokio::spawn(async move {
                tokio::time::sleep(grace).await;
                process.client.close().await;
            });
        }
        None => client.close().await,
    }
    Ok(Answer {
        initialize,
        settings,
        usage: usage.map(|usage| (usage, asked_at)),
        workspace: None,
    })
}

/// The last answer of an instance's Claude, as long as the instance stays as it was.
struct Known {
    instance: Value,
    fresh_until: Option<Instant>,
    /// Stands in once, without its usage, for a check that fails.
    last_good: Option<Answer>,
}

static KNOWN: LazyLock<Mutex<HashMap<String, Known>>> = LazyLock::new(Mutex::default);

/// `Cache.invalidateAll(capabilitiesProbeCache)`: the next check asks again.
pub(super) fn forget_answer(instance_id: &str) {
    if let Some(known) = lock(&KNOWN).get_mut(instance_id) {
        known.fresh_until = None;
    }
}

/// `resolveCapabilities`.
async fn capabilities(
    instance_id: &str,
    instance: &Value,
    launch: &claude::Launch,
    cwd: &Path,
) -> Result<Answer, Unanswered> {
    let mut last_good = None;
    if let Some(known) = lock(&KNOWN).get(instance_id)
        && known.instance == *instance
    {
        if known
            .fresh_until
            .is_some_and(|until| until > Instant::now())
            && let Some(answer) = &known.last_good
        {
            return Ok(answer.clone());
        }
        last_good = known.last_good.clone();
    }
    let answered = ask(launch, cwd, false).await;
    let workspace = reset_credits::claude_organization(instance, launch).await;
    let remember = |fresh_until, last_good| {
        let known = Known {
            instance: instance.clone(),
            fresh_until,
            last_good,
        };
        lock(&KNOWN).insert(instance_id.to_owned(), known);
    };
    match answered {
        Ok(mut answer) => {
            answer.workspace = workspace;
            let listed = answer.initialize["models"].as_array();
            let listed = listed.map_or(&[][..], Vec::as_slice);
            super::claude_routes::record(instance_id, instance, cwd, listed);
            let has_usage = answer.usage.is_some();
            let fresh_until = has_usage.then(|| Instant::now() + ANSWER_TTL);
            remember(fresh_until, Some(answer.clone()));
            Ok(answer)
        }
        Err(failure) => {
            remember(None, None);
            let same = last_good.filter(|answer| answer.workspace == workspace);
            same.map(|answer| Answer {
                usage: None,
                ..answer
            })
            .ok_or(failure)
        }
    }
}

/// `checkUsageLimits`: the usage and the account it belongs to; `None` for a disabled instance.
pub(super) async fn usage(
    instance_id: &str,
    instance: &Value,
    cwd: &Path,
    current: &Value,
) -> Option<(Value, Map<String, Value>)> {
    if instance["enabled"] == false || instance["config"]["enabled"] == false {
        return None;
    }
    let launch = claude::launch_base(instance);
    let Ok(answer) = ask(&launch, cwd, true).await else {
        return Some((claude_usage::limits(None), Map::new()));
    };
    let filled = |key: &str| answer.account(key).filter(|value| !value.is_empty());
    let has_token = process_env(&launch, "CLAUDE_CODE_OAUTH_TOKEN")
        .is_some_and(|token| !token.trim().is_empty());
    let uses_sign_in =
        filled("subscriptionType").is_some() && filled("apiKeySource").is_none() && !has_token;
    let workspace = if uses_sign_in {
        reset_credits::claude_organization(instance, &launch).await
    } else {
        None
    };
    let mut auth = Map::new();
    if let Some(email) = filled("email") {
        auth.insert("email".into(), json!(email));
    }
    if let Some(workspace) = workspace {
        auth.insert("workspaceId".into(), json!(workspace));
    }
    let is_other = auth.iter().any(|(key, value)| {
        let known = current["auth"][key.as_str()]
            .as_str()
            .map(str::to_lowercase);
        known.is_some() && known != value.as_str().map(str::to_lowercase)
    });
    if is_other {
        lock(&KNOWN).remove(instance_id);
    }
    let mut limits = claude_usage::limits(answer.usage.as_ref());
    if uses_sign_in
        && limits["unavailable"].is_null()
        && let Some(version) = str_field(current, "version").filter(|version| !version.is_empty())
        && let Some(credits) = reset_credits::read_claude(instance, &launch, version).await
    {
        limits["resetCredits"] = credits;
    }
    Some((limits, auth))
}

/// `parseClaudeInitializationCommands` + `dedupeSlashCommands`: names match case-blind, and a
/// later duplicate fills a description or hint the first lacked.
fn claude_commands(listed: &Value) -> Vec<Value> {
    let compact = json!({"name": "compact", "description": "Summarize the conversation and reduce context usage"});
    let mut commands = vec![compact];
    for command in listed.as_array().into_iter().flatten() {
        let trimmed = |key: &str| {
            command[key]
                .as_str()
                .map(str::trim)
                .filter(|text| !text.is_empty())
        };
        let Some(name) = trimmed("name") else {
            continue;
        };
        let mut entry = json!({"name": name});
        if let Some(description) = trimmed("description") {
            entry["description"] = json!(description);
        }
        if let Some(hint) = trimmed("argumentHint") {
            entry["input"] = json!({"hint": hint});
        }
        let key = name.to_lowercase();
        match commands
            .iter_mut()
            .find(|c| c["name"].as_str().is_some_and(|n| n.to_lowercase() == key))
        {
            Some(existing) => {
                if existing["description"].is_null() && !entry["description"].is_null() {
                    existing["description"] = entry["description"].clone();
                }
                if existing["input"]["hint"].is_null() && !entry["input"].is_null() {
                    existing["input"] = entry["input"].clone();
                }
            }
            None => commands.push(entry),
        }
    }
    commands
}

/// `probeClaudeWorkspaceSnapshot`: the skills in Claude's files and the commands it names in
/// `cwd`. A deleted folder can never answer, so it is not left pending.
pub(super) async fn scan(instance: Value, cwd: &Path) -> Option<Found> {
    let launch = Arc::new(claude::launch_base(&instance));
    let (files, folder) = (launch.clone(), cwd.to_owned());
    let read = move || super::claude_skills::discover(&files, &folder);
    let skills = tokio::task::spawn_blocking(read).await.ok()?;
    let exists = cwd.exists();
    let commands = async {
        let process = control(&launch, cwd)?;
        let initialize = json!({"subtype": "initialize", "systemPrompt": [""]});
        let initialize = process.client.control(initialize).await;
        process.client.close().await;
        Some(claude_commands(&initialize.ok()?["commands"]))
    };
    let commands = if exists { commands.await } else { None };
    Some(Found {
        skills,
        pending: Some(exists && commands.is_none()),
        slash_commands: commands,
        models: Models::Machine,
    })
}

/// `checkClaudeProviderStatus`.
pub(super) async fn check(instance_id: &str, instance: &Value, cwd: &Path) -> Value {
    let launch = claude::launch_base(instance);
    let limit = probe_limit(&launch.env, "CLAUDE", VERSION_TIMEOUT);
    let version = match run_version(&launch.binary, cwd, &launch.env, limit).await {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return json!({"installed": false, "version": null, "status": "error",
                "auth": {"status": "unknown"},
                "models": claude_catalog::all_models(&instance["config"]),
                "message": "Claude Agent CLI (`claude`) was not found on PATH."});
        }
        Err(error) => {
            let message = if error.kind() == std::io::ErrorKind::TimedOut {
                "Claude Agent CLI is installed but failed to run. Timed out while running command."
            } else {
                "Failed to execute Claude Agent CLI health check."
            };
            return json!({"installed": true, "version": null, "status": "error",
                "auth": {"status": "unknown"},
                "models": claude_catalog::all_models(&instance["config"]),
                "message": message});
        }
        Ok((false, version)) => {
            return json!({"installed": true, "version": version, "status": "error",
                "auth": {"status": "unknown"},
                "models": claude_catalog::all_models(&instance["config"]),
                "message": "Claude Agent CLI is installed but failed to run."});
        }
        Ok((true, version)) => version,
    };
    let mut fields = Map::new();
    fields.insert("installed".into(), json!(true));
    fields.insert("version".into(), json!(version));
    fields.insert(
        "setup".into(),
        json!({"canAuthenticate": true, "canInstall": false}),
    );
    fields.insert(
        "continuation".into(),
        json!({"groupKey": continuation_group_key("claudeAgent", "claudeAgent", instance)}),
    );
    let required = claude_catalog::update_required_models(version.as_deref());
    if !required.is_empty() {
        fields.insert("updateRequiredModels".into(), Value::Array(required));
    }
    let answer = match capabilities(instance_id, instance, &launch, cwd).await {
        Ok(answer) => answer,
        Err(failure) => {
            fields.insert("status".into(), json!("warning"));
            fields.insert("auth".into(), json!({"status": "unknown"}));
            let config = &instance["config"];
            let (models, _) =
                claude_catalog::installed_models(version.as_deref(), config, &[], None);
            fields.insert("models".into(), json!(models));
            fields.insert("slashCommands".into(), json!(claude_commands(&Value::Null)));
            let message = match failure {
                Unanswered::TimedOut(limit) => format!(
                    "Timed out after {}s while checking Claude account status.",
                    limit.as_secs_f64()
                ),
                Unanswered::Failed => {
                    "Claude Agent CLI failed while checking account status.".to_owned()
                }
            };
            fields.insert("message".into(), json!(message));
            return Value::Object(fields);
        }
    };
    let (initialize, settings) = (&answer.initialize, answer.settings.as_ref());
    let reported = initialize["models"].as_array().cloned().unwrap_or_default();
    let (models, reports_gateway) = claude_catalog::installed_models(
        version.as_deref(),
        &instance["config"],
        &reported,
        settings,
    );
    let commands = claude_commands(&initialize["commands"]);
    let account = &initialize["account"];
    let launch_env = launch_auth_env(&launch);
    let base_url = match settings {
        Some(settings) => settings["effective"]["env"]["ANTHROPIC_BASE_URL"].as_str(),
        // Without the CLI's merged settings, the launch endpoint still outranks files and env.
        None => launch_env.get("ANTHROPIC_BASE_URL").and_then(Value::as_str),
    };
    let base_url = base_url.map(str::to_owned).or_else(|| {
        let files = settings_env(&launch, cwd);
        let listed = files.get("ANTHROPIC_BASE_URL").and_then(Value::as_str);
        listed
            .map(str::to_owned)
            .or_else(|| process_env(&launch, "ANTHROPIC_BASE_URL"))
    });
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
        .filter(|subscription| !subscription.is_empty());
    let email = account["email"].as_str();
    let has_key = api_key_source.is_some_and(|s| s != "none");
    let authenticated = api_provider.is_some_and(|p| p != "firstParty")
        || token_source != Some("none")
        || has_key
        || email.is_some()
        || subscription.is_some();
    if endpoint.is_none() && !authenticated {
        forget_answer(instance_id);
        fields.insert("status".into(), json!("error"));
        fields.insert("auth".into(), json!({"status": "unauthenticated"}));
        fields.insert("models".into(), Value::Array(models));
        fields.insert("slashCommands".into(), Value::Array(commands));
        let own = launch
            .env
            .iter()
            .rev()
            .find(|(key, _)| key == "CLAUDE_CONFIG_DIR");
        let config_dir = own
            .map(|(_, dir)| dir.clone())
            .or_else(|| std::env::var("CLAUDE_CONFIG_DIR").ok());
        let message = match config_dir {
            Some(dir) => super::claude_outcome::signed_out_message(Some(&dir), &cwd.to_string_lossy()),
            None => "Claude Code is not signed in. Sign in to Claude Code in this provider's settings, or run `claude auth login`, then try again.".to_owned(),
        };
        fields.insert("message".into(), json!(message));
        return Value::Object(fields);
    }
    let mut auth = json!({"status": "authenticated"});
    if let Some(email) = email {
        auth["email"] = json!(email);
    }
    if let Some(workspace) = &answer.workspace {
        auth["workspaceId"] = json!(workspace);
    }
    if api_provider == Some("bedrock") {
        auth["type"] = json!("bedrock");
        auth["label"] = json!("Amazon Bedrock");
    } else if let Some(endpoint) = &endpoint {
        auth["type"] = json!("customEndpoint");
        auth["label"] = json!("Custom API endpoint");
        auth["endpoint"] = json!(endpoint);
    } else if has_key || is_api_key(token_source.unwrap_or_default()) {
        auth["type"] = json!("apiKey");
        auth["label"] = json!("Claude API Key");
    } else if let Some(subscription) = subscription {
        auth["type"] = json!(subscription);
        auth["label"] = json!(subscription_label(subscription));
    }
    let mut usage_limits = claude_usage::limits(answer.usage.as_ref());
    if let (Some(_), Some(version), true) = (
        subscription,
        version.as_deref(),
        usage_limits["unavailable"].is_null(),
    ) && let Some(credits) = reset_credits::read_claude(instance, &launch, version).await
    {
        usage_limits["resetCredits"] = credits;
    }
    fields.insert("status".into(), json!("ready"));
    fields.insert("auth".into(), auth);
    if let Some(message) = claude_catalog::upgrade_message(version.as_deref(), None) {
        fields.insert("message".into(), json!(message));
    }
    // Claude Code lists gateway models only while its gateway cache holds this base URL.
    if !reports_gateway {
        fields.insert("modelsIncomplete".into(), json!(true));
    }
    fields.insert("models".into(), Value::Array(models));
    fields.insert("slashCommands".into(), Value::Array(commands));
    fields.insert("usageLimits".into(), usage_limits);
    Value::Object(fields)
}

/// Lowercase, without the separators the CLI's versions spell differently.
fn squashed(value: &str) -> String {
    let is_separator = |c: &char| c.is_whitespace() || matches!(c, '_' | '-');
    value
        .to_lowercase()
        .chars()
        .filter(|c| !is_separator(c))
        .collect()
}

/// `normalizeClaudeAuthMethod`.
fn is_api_key(token_source: &str) -> bool {
    let source = squashed(token_source);
    ["apikey", "anthropicapikey", "anthropicauthtoken"].contains(&source.as_str())
}

/// `formatClaudeSubscriptionAuthLabel`.
fn subscription_label(subscription: &str) -> String {
    let plan = match squashed(subscription).as_str() {
        "claudemaxsubscription" | "claudemax5xsubscription" | "max" | "maxplan" | "max5" => {
            "Max".to_owned()
        }
        "claudemax20xsubscription" | "max20" => "Ultra".to_owned(),
        "claudeenterprisesubscription" | "enterprise" => "Enterprise".to_owned(),
        "claudeteamsubscription" | "team" => "Team".to_owned(),
        "claudeprosubscription" | "pro" => "Pro".to_owned(),
        "claudefreesubscription" | "free" => "Free".to_owned(),
        _ => title_case(subscription),
    };
    let known = squashed(&plan);
    match (known.starts_with("claude"), known.ends_with("subscription")) {
        (true, true) => plan,
        (true, false) => format!("{plan} Subscription"),
        (false, true) => format!("Claude {plan}"),
        (false, false) => format!("Claude {plan} Subscription"),
    }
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
