//! Pi's status probe (`checkPiProviderStatus` in `packages/provider-pi/src/server/status.ts`):
//! `pi --version`, then a short-lived `--no-session` RPC process for Pi's active model, model
//! inventory and commands, and a second one without extensions or tools for the models text
//! generation can load.

use std::path::Path;
use std::time::Duration;

use serde_json::{Value, json};
use tokio::process::Command;

use super::pi_launch::{self, RpcLaunch};
use super::pi_rpc::PiClient;
use super::status::{PROBE_ENV, parse_version, probe_limit};
use crate::orchestration::str_field;

const VERSION_TIMEOUT: Duration = Duration::from_secs(10);
/// `PI_RPC_DISCOVERY_TIMEOUT_MS`.
const DISCOVERY_TIMEOUT: Duration = Duration::from_secs(30);
/// `PI_TEXT_GENERATION_DISCOVERY_TIMEOUT_MS`.
const TEXT_GENERATION_TIMEOUT: Duration = Duration::from_secs(5);
/// `DEFAULT_TIMEOUT_MS` for `pi auth check`.
const AUTH_CHECK_TIMEOUT: Duration = Duration::from_secs(4);
const PROJECT_TRUST_ARGUMENTS: &[&str] = &["--approve", "-a", "--no-approve", "-na"];
const THINKING_LEVELS: &[(&str, &str)] = &[
    ("off", "Off"),
    ("minimal", "Minimal"),
    ("low", "Low"),
    ("medium", "Medium"),
    ("high", "High"),
    ("xhigh", "Extra High"),
    ("max", "Max"),
];
/// `PI_ANTHROPIC_FAST_MODE_MODELS`.
const ANTHROPIC_FAST_MODE_MODELS: &[&str] =
    &["claude-fable-5-2", "claude-mythos-5-2", "claude-opus-5-5"];

fn default_model() -> Value {
    json!({"slug": "default", "name": "Pi default", "isCustom": false,
        "capabilities": {"optionDescriptors": []}})
}

fn fields(installed: bool, version: Option<&str>, status: &str, auth: Value) -> Value {
    json!({"installed": installed, "version": version, "status": status, "auth": auth,
        "setup": {"canAuthenticate": false, "canInstall": false},
        "models": [default_model()]})
}

fn with_message(mut fields: Value, message: &str) -> Value {
    fields["message"] = json!(message);
    fields
}

fn probe_env(instance: &Value) -> Vec<(String, String)> {
    let mut env = super::acp_flavor::instance_env(instance);
    env.push((PROBE_ENV.0.to_owned(), PROBE_ENV.1.to_owned()));
    env
}

/// `clampPiThinkingLevel`.
fn clamp_thinking(requested: Option<&str>, levels: &[&'static str]) -> Option<&'static str> {
    let requested = requested?;
    let index = THINKING_LEVELS
        .iter()
        .position(|(id, _)| *id == requested)?;
    if let Some(exact) = levels.iter().find(|level| **level == requested) {
        return Some(exact);
    }
    for (id, _) in &THINKING_LEVELS[index + 1..] {
        if let Some(found) = levels.iter().find(|level| *level == id) {
            return Some(found);
        }
    }
    for (id, _) in THINKING_LEVELS[..index].iter().rev() {
        if let Some(found) = levels.iter().find(|level| *level == id) {
            return Some(found);
        }
    }
    levels.first().copied()
}

/// `piModelCapabilities`: the thinking levels a reasoning model maps and its service tiers.
fn model_capabilities(model: &Value, default_thinking: Option<&str>) -> Value {
    let mut descriptors = Vec::new();
    if model["reasoning"] == true {
        let map = model["thinkingLevelMap"].as_object();
        let levels: Vec<&'static str> = THINKING_LEVELS
            .iter()
            .map(|(id, _)| *id)
            .filter(|level| {
                let mapped = map.and_then(|map| map.get(*level));
                if mapped.is_some_and(Value::is_null) {
                    return false;
                }
                !matches!(*level, "xhigh" | "max") || mapped.is_some()
            })
            .collect();
        if !levels.is_empty() {
            let default = clamp_thinking(default_thinking, &levels);
            let options: Vec<Value> = levels
                .iter()
                .map(|level| {
                    let label = THINKING_LEVELS
                        .iter()
                        .find(|(id, _)| id == level)
                        .map_or(*level, |(_, label)| label);
                    let mut option = json!({"id": level, "label": label});
                    if Some(*level) == default {
                        option["isDefault"] = json!(true);
                    }
                    option
                })
                .collect();
            descriptors.push(
                json!({"id": "thinking", "label": "Thinking", "type": "select", "options": options}),
            );
        }
    }
    let fast = model["api"] == "anthropic-messages"
        && model["id"]
            .as_str()
            .is_some_and(|id| ANTHROPIC_FAST_MODE_MODELS.contains(&id));
    let tiers = match &model["serviceTiers"] {
        Value::Null if fast => Some(vec![json!({"id": "fast", "name": "Fast"})]),
        Value::Array(tiers) => Some(tiers.clone()),
        _ => None,
    };
    if let Some(tiers) = tiers {
        let mut seen = vec!["default".to_owned()];
        let mut options = Vec::new();
        for tier in &tiers {
            let Some(id) = tier["id"].as_str().filter(|id| !id.trim().is_empty()) else {
                continue;
            };
            if seen.iter().any(|known| known == id) {
                continue;
            }
            seen.push(id.to_owned());
            let label = tier["name"]
                .as_str()
                .filter(|name| !name.trim().is_empty())
                .unwrap_or(id);
            let mut option = json!({"id": id, "label": label});
            if let Some(description) = tier["description"]
                .as_str()
                .filter(|d| !d.trim().is_empty())
            {
                option["description"] = json!(description);
            }
            options.push(option);
        }
        if !options.is_empty() {
            let mut all = vec![json!({"id": "default", "label": "Standard", "isDefault": true})];
            all.extend(options);
            descriptors.push(json!({"id": "serviceTier", "label": "Service Tier",
                "type": "select", "options": all, "currentValue": "default"}));
        }
    }
    json!({"optionDescriptors": descriptors})
}

/// `parseDiscoveredModels`; `None` for an invalid inventory.
fn discovered_models(data: &Value, state: &Value) -> Option<Vec<Value>> {
    let models = data["models"].as_array()?;
    let active_provider = str_field(&state["model"], "provider");
    let active_id = str_field(&state["model"], "id");
    let mut seen = std::collections::HashSet::new();
    let mut parsed = Vec::new();
    for model in models {
        let provider = str_field(model, "provider").filter(|p| !p.trim().is_empty())?;
        let id = str_field(model, "id").filter(|id| !id.trim().is_empty())?;
        let slug = format!("{provider}/{id}");
        if !seen.insert(slug.clone()) {
            continue;
        }
        let thinking = (Some(provider) == active_provider && Some(id) == active_id)
            .then(|| str_field(state, "thinkingLevel"))
            .flatten();
        parsed.push(json!({
            "slug": slug,
            "name": str_field(model, "name").unwrap_or(&slug),
            "subProvider": provider,
            "isCustom": false,
            "capabilities": model_capabilities(model, thinking),
        }));
    }
    Some(parsed)
}

fn trimmed<'a>(value: &'a Value, key: &str) -> Option<&'a str> {
    value[key].as_str().map(str::trim).filter(|s| !s.is_empty())
}

/// `parsePiDiscoveredCommands` + `withPiBuiltinSlashCommands`.
fn discovered_commands(data: Option<&Value>) -> (Vec<Value>, Vec<Value>) {
    let mut commands = vec![json!({"name": "compact",
        "description": "Summarize the conversation and reduce context usage",
        "input": {"hint": "Optional instructions"}})];
    let mut skills = Vec::new();
    for command in data
        .and_then(|data| data["commands"].as_array())
        .into_iter()
        .flatten()
    {
        let Some(name) = trimmed(command, "name") else {
            continue;
        };
        let description = trimmed(command, "description");
        if trimmed(command, "source") == Some("skill") {
            let name = name.strip_prefix("skill:").unwrap_or(name);
            if name.is_empty() {
                continue;
            }
            let info = &command["sourceInfo"];
            let face = &command["interface"];
            let path = trimmed(info, "path")
                .or_else(|| trimmed(command, "path"))
                .map_or_else(|| format!("pi:skill:{name}"), str::to_owned);
            let scope = trimmed(info, "scope")
                .or_else(|| trimmed(command, "location"))
                .map(|scope| match scope.to_lowercase().as_str() {
                    "global" | "personal" => "user".to_owned(),
                    "workspace" | "local" => "project".to_owned(),
                    _ => scope.to_owned(),
                });
            let mut skill = json!({"name": name, "path": path, "enabled": true});
            if let Some(description) = description {
                skill["description"] = json!(description);
            }
            if let Some(scope) = scope {
                skill["scope"] = json!(scope);
            }
            for key in ["displayName", "shortDescription"] {
                if let Some(value) = trimmed(command, key)
                    .or_else(|| trimmed(info, key))
                    .or_else(|| trimmed(face, key))
                {
                    skill[key] = json!(value);
                }
            }
            skills.push(skill);
            continue;
        }
        if name == "compact" {
            continue;
        }
        let mut entry = json!({"name": name});
        if let Some(description) = description {
            entry["description"] = json!(description);
        }
        commands.push(entry);
    }
    (commands, skills)
}

/// A short-lived `--no-session` Pi (`makePiDiscoveryConnection`).
fn discovery_client(
    binary: &str,
    launch_args: &[String],
    env: &[(String, String)],
    cwd: &Path,
    text_generation: bool,
) -> Result<std::sync::Arc<PiClient>, String> {
    let built = RpcLaunch {
        launch_args,
        ephemeral: true,
        short_lived: true,
        disable_extensions: text_generation,
        disable_tools: text_generation,
        ..Default::default()
    }
    .build();
    let mut env = env.to_vec();
    env.extend(built.env);
    let (client, _events) = PiClient::spawn(binary, &built.args, cwd, &env, &built.env_remove, None)
        .map_err(|error| error.to_string())?;
    Ok(client)
}

/// `discoverPiCommandsForCwd`: the commands and skills Pi offers in `cwd`.
pub(super) async fn scan(instance: &Value, cwd: &Path) -> Option<(Vec<Value>, Vec<Value>)> {
    let config = &instance["config"];
    let binary = str_field(config, "binaryPath")
        .map(str::trim)
        .filter(|path| !path.is_empty())
        .unwrap_or("pi");
    let arguments = str_field(config, "launchArgs").unwrap_or_default();
    let arguments = pi_launch::resolve_launch_args(arguments).ok()?;
    let env = probe_env(instance);
    let limit = probe_limit(&env, "PI", DISCOVERY_TIMEOUT);
    let client = discovery_client(binary, &arguments, &env, cwd, false).ok()?;
    let commands = client
        .request(json!({"type": "get_commands"}), limit)
        .await;
    client.terminate().await;
    Some(discovered_commands(Some(&commands.ok()?)))
}

struct Inventory {
    state: Value,
    models: Value,
    commands: Option<Value>,
}

/// `readPiInventory`; `Err(true)` when Pi exited before answering.
async fn read_inventory(
    binary: &str,
    launch_args: &[String],
    env: &[(String, String)],
    cwd: &Path,
) -> Result<Inventory, bool> {
    let client = discovery_client(binary, launch_args, env, cwd, false).map_err(|_| false)?;
    let limit = probe_limit(env, "PI", DISCOVERY_TIMEOUT);
    let exited = |error: &String| error.contains("the process exited");
    let result = async {
        let state = client
            .request(json!({"type": "get_state"}), limit)
            .await
            .map_err(|error| exited(&error))?;
        let models = client
            .request(json!({"type": "get_available_models"}), limit)
            .await
            .map_err(|error| exited(&error))?;
        let commands = client
            .request(json!({"type": "get_commands"}), limit)
            .await
            .ok();
        Ok(Inventory {
            state,
            models,
            commands,
        })
    }
    .await;
    client.terminate().await;
    result
}

/// `discoverPiTextGenerationModelSlugs`: `None` when the probe gave no answer in time.
async fn text_generation_slugs(
    binary: &str,
    launch_args: &[String],
    env: &[(String, String)],
    cwd: &Path,
) -> Option<Vec<String>> {
    let client = discovery_client(binary, launch_args, env, cwd, true).ok()?;
    let answer = tokio::time::timeout(
        TEXT_GENERATION_TIMEOUT,
        client.request(json!({"type": "get_available_models"}), DISCOVERY_TIMEOUT),
    )
    .await;
    client.terminate().await;
    match answer {
        Ok(Ok(data)) => discovered_models(&data, &Value::Null).map(|models| {
            models
                .iter()
                .filter_map(|model| model["slug"].as_str().map(str::to_owned))
                .collect()
        }),
        // Pi exits before answering when launch args name a provider only an extension registers.
        Ok(Err(error)) if error.contains("the process exited") => Some(Vec::new()),
        _ => None,
    }
}

async fn run(
    binary: &str,
    args: &[&str],
    env: &[(String, String)],
    timeout: Duration,
) -> std::io::Result<std::process::Output> {
    tokio::time::timeout(
        timeout,
        Command::new(binary)
            .args(args)
            .envs(env.iter().map(|(k, v)| (k.as_str(), v.as_str())))
            .stdin(std::process::Stdio::null())
            .kill_on_drop(true)
            .output(),
    )
    .await
    .map_err(|_| std::io::Error::new(std::io::ErrorKind::TimedOut, "timed out"))?
}

/// `describeUnavailablePiModel`.
async fn describe_unavailable(
    binary: &str,
    env: &[(String, String)],
    launch_args: &[String],
    provider: &str,
    id: &str,
) -> String {
    let label = format!("Pi default ({provider}/{id})");
    let unavailable = format!(
        "{label} uses {provider}, which has no available models in Pi. Choose another model, or check that provider's setup and the Pi launch arguments."
    );
    if launch_args.iter().any(|arg| arg == "--api-key") {
        return unavailable;
    }
    let output = run(
        binary,
        &[
            "auth",
            "check",
            "--provider",
            provider,
            "--json",
            "--no-refresh",
        ],
        env,
        probe_limit(env, "PI", AUTH_CHECK_TIMEOUT),
    )
    .await
    .ok();
    let missing = output
        .and_then(|output| serde_json::from_slice::<Value>(&output.stdout).ok())
        .is_some_and(|check| check["reason"] == "credentials_not_configured");
    if missing {
        format!(
            "{label} has no credentials configured for {provider}. Choose another model, or run `pi` in a terminal and use /login or configure its API key."
        )
    } else {
        unavailable
    }
}

/// The version advisory is added by [`super::maintenance::enrich`].
pub async fn probe_pi(instance: &Value, probe_cwd: &Path) -> Value {
    probe_pi_fields(instance, probe_cwd).await
}

async fn probe_pi_fields(instance: &Value, probe_cwd: &Path) -> Value {
    let config = &instance["config"];
    let binary = str_field(config, "binaryPath")
        .map(str::trim)
        .filter(|path| !path.is_empty())
        .unwrap_or("pi")
        .to_owned();
    let env = probe_env(instance);
    let unknown = || json!({"status": "unknown"});
    let limit = probe_limit(&env, "PI", VERSION_TIMEOUT);
    let version = match run(&binary, &["--version"], &env, limit).await {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return with_message(
                fields(false, None, "error", unknown()),
                "Pi CLI (`pi`) is not installed or not on PATH. Install with `npm install -g --ignore-scripts @earendil-works/pi-coding-agent`.",
            );
        }
        Err(error) if error.kind() == std::io::ErrorKind::TimedOut => {
            return with_message(
                fields(true, None, "error", unknown()),
                "Pi CLI is installed but timed out while running `pi --version`.",
            );
        }
        Err(_) => {
            return with_message(
                fields(true, None, "error", unknown()),
                "Failed to execute Pi CLI health check.",
            );
        }
        Ok(output) => {
            let version = parse_version(&String::from_utf8_lossy(&output.stdout))
                .or_else(|| parse_version(&String::from_utf8_lossy(&output.stderr)));
            if !output.status.success() {
                return with_message(
                    fields(true, version.as_deref(), "error", unknown()),
                    "Pi CLI is installed but failed to run.",
                );
            }
            match version {
                Some(version) => version,
                None => {
                    return with_message(
                        fields(true, None, "error", unknown()),
                        "T3 Code could not determine the Pi version. Update Pi, then refresh its status.",
                    );
                }
            }
        }
    };
    let launch_args =
        match pi_launch::resolve_launch_args(str_field(config, "launchArgs").unwrap_or_default()) {
            Ok(args) => args,
            Err(message) => {
                return with_message(fields(true, Some(&version), "error", unknown()), &message);
            }
        };
    let _ = std::fs::create_dir_all(probe_cwd);
    let limit = probe_limit(&env, "PI", DISCOVERY_TIMEOUT);
    let discovery = tokio::time::timeout(limit, async {
        let text_generation = text_generation_slugs(&binary, &launch_args, &env, probe_cwd);
        let inventory = async {
            match read_inventory(&binary, &launch_args, &env, probe_cwd).await {
                // A startup dialog can never be answered in RPC mode: decline project trust.
                Err(true)
                    if !launch_args
                        .iter()
                        .any(|arg| PROJECT_TRUST_ARGUMENTS.contains(&arg.as_str())) =>
                {
                    let mut declined = launch_args.clone();
                    declined.push("--no-approve".into());
                    read_inventory(&binary, &declined, &env, probe_cwd).await
                }
                other => other,
            }
        };
        let (text_generation, inventory) = tokio::join!(text_generation, inventory);
        (text_generation, inventory)
    })
    .await;
    let (text_generation, inventory) = match discovery {
        Err(_) => {
            return with_message(
                fields(true, Some(&version), "ready", unknown()),
                "Pi is available, but model and command discovery needs interactive input. The live session will handle it.",
            );
        }
        Ok((text_generation, Ok(inventory))) => (text_generation, inventory),
        Ok((_, Err(_))) => {
            return with_message(
                fields(true, Some(&version), "ready", unknown()),
                "Pi is available, but T3 Code could not refresh its models and commands. The live session will retry startup.",
            );
        }
    };
    let Some(discovered) = discovered_models(&inventory.models, &inventory.state) else {
        return with_message(
            fields(true, Some(&version), "ready", unknown()),
            "Pi is available, but T3 Code could not refresh its models and commands. The live session will retry startup.",
        );
    };
    let (slash_commands, skills) = discovered_commands(inventory.commands.as_ref());
    let authenticated = !discovered.is_empty();
    let active_provider = str_field(&inventory.state["model"], "provider");
    let active_id = str_field(&inventory.state["model"], "id");
    let unavailable = match (active_provider, active_id) {
        (Some(provider), Some(id))
            if !discovered
                .iter()
                .any(|model| model["subProvider"] == provider) =>
        {
            Some((provider.to_owned(), id.to_owned()))
        }
        _ => None,
    };
    let mut models = vec![default_model()];
    for mut model in discovered {
        if let Some(slugs) = &text_generation
            && !model["slug"]
                .as_str()
                .is_some_and(|slug| slugs.iter().any(|known| known == slug))
        {
            model["supportsTextGeneration"] = json!(false);
        }
        models.push(model);
    }
    let message = if !authenticated {
        Some("Pi has no usable models. Run `pi` in a terminal and use /login, or configure an API key in ~/.pi/agent.".to_owned())
    } else if let Some((provider, id)) = unavailable {
        Some(describe_unavailable(&binary, &env, &launch_args, &provider, &id).await)
    } else {
        None
    };
    let auth = json!({"status": if authenticated { "authenticated" } else { "unauthenticated" },
        "type": "pi"});
    let mut out = fields(
        true,
        Some(&version),
        if authenticated { "ready" } else { "warning" },
        auth,
    );
    out["models"] = Value::Array(models);
    out["slashCommands"] = Value::Array(slash_commands);
    out["skills"] = Value::Array(skills);
    if let Some(message) = message {
        out["message"] = json!(message);
    }
    if text_generation.as_ref().is_some_and(Vec::is_empty) {
        out["supportsTextGeneration"] = json!(false);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reasoning_models_offer_their_mapped_thinking_levels() {
        let caps = model_capabilities(
            &json!({"reasoning": true, "thinkingLevelMap": {"minimal": null, "low": null,
                "medium": null, "xhigh": "x"}}),
            Some("high"),
        );
        let ids: Vec<&str> = caps["optionDescriptors"][0]["options"]
            .as_array()
            .unwrap()
            .iter()
            .map(|o| o["id"].as_str().unwrap())
            .collect();
        assert_eq!(ids, vec!["off", "high", "xhigh"]);
        assert_eq!(
            caps["optionDescriptors"][0]["options"][1]["isDefault"],
            true
        );
    }
}
