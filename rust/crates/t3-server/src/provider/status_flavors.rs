//! Status probes for the dedicated ACP flavors (`checkFxProviderStatus` in
//! `packages/provider-fx/src/server/status.ts`, `checkKiroProviderStatus` in
//! `packages/provider-kiro/src/server/status.ts`). Both read the CLI's own status commands and
//! never open a session, which would be saved or start MCP servers.

use std::path::Path;
use std::time::Duration;

use serde_json::{Value, json};
use tokio::process::Command;

use super::acp::{AcpClient, Spawn};
use super::acp_flavor::{self, Flavor};
use super::status::{PROBE_ENV, parse_version, probe_limit};
use crate::agent_scope::Agent;
use crate::orchestration::str_field;

/// `VERSION_PROBE_TIMEOUT_MS`.
const VERSION_TIMEOUT: Duration = Duration::from_secs(10);
/// `AUTH_PROBE_TIMEOUT_MS`.
const AUTH_TIMEOUT: Duration = Duration::from_secs(10);

struct Output {
    code: i32,
    stdout: String,
    stderr: String,
}

enum RunError {
    Missing,
    Failed,
}

/// `spawnAndCollect` under a deadline (`Effect.timeoutOption`).
async fn run(
    binary: &str,
    args: &[&str],
    env: &[(String, String)],
    timeout: Duration,
) -> Result<Output, RunError> {
    let mut command = Command::new(binary);
    command
        .args(args)
        .envs(env.iter().map(|(k, v)| (k.as_str(), v.as_str())))
        .stdin(std::process::Stdio::null())
        .kill_on_drop(true);
    let output = tokio::time::timeout(timeout, command.output())
        .await
        .map_err(|_| RunError::Failed)?
        .map_err(|error| {
            if error.kind() == std::io::ErrorKind::NotFound {
                RunError::Missing
            } else {
                RunError::Failed
            }
        })?;
    Ok(Output {
        code: output.status.code().unwrap_or(-1),
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
    })
}

/// `parseCliVersionResult`: the version from stdout, else stderr.
fn version_of(output: &Output) -> Option<String> {
    parse_version(&output.stdout).or_else(|| parse_version(&output.stderr))
}

fn non_empty(value: Option<&str>) -> Option<&str> {
    value.map(str::trim).filter(|value| !value.is_empty())
}

/// The instance's environment with `providerProbeEnvironment` on top.
fn probe_env(instance: &Value) -> Vec<(String, String)> {
    let mut env = acp_flavor::instance_env(instance);
    env.push((PROBE_ENV.0.to_owned(), PROBE_ENV.1.to_owned()));
    env
}

/// The process environment a probe sees: the server's own, then the instance's.
fn env_var(env: &[(String, String)], name: &str) -> Option<String> {
    env.iter()
        .rev()
        .find(|(key, _)| key == name)
        .map(|(_, value)| value.clone())
        .or_else(|| std::env::var(name).ok())
}

fn binary(instance: &Value, default: &str) -> String {
    non_empty(str_field(&instance["config"], "binaryPath"))
        .unwrap_or(default)
        .to_owned()
}

fn probe(installed: bool, version: Option<String>, status: &str, auth: Value) -> Value {
    json!({"installed": installed, "version": version, "status": status, "auth": auth,
        "setup": {"canAuthenticate": false, "canInstall": false}})
}

fn with_message(mut probe: Value, message: &str) -> Value {
    probe["message"] = json!(message);
    probe
}

/// The version check every flavor starts with; `Err` is the finished snapshot fields.
async fn check_version(
    provider: &str,
    binary: &str,
    env: &[(String, String)],
    missing: &str,
    failed: &str,
    broken: &str,
) -> Result<Option<String>, Value> {
    match run(
        binary,
        &["--version"],
        env,
        probe_limit(env, provider, VERSION_TIMEOUT),
    )
    .await
    {
        Err(RunError::Missing) => Err(with_message(
            probe(false, None, "error", json!({"status": "unknown"})),
            missing,
        )),
        Err(RunError::Failed) => Err(with_message(
            probe(true, None, "error", json!({"status": "unknown"})),
            failed,
        )),
        Ok(output) if output.code != 0 => Err(with_message(
            probe(
                true,
                version_of(&output),
                "error",
                json!({"status": "unknown"}),
            ),
            broken,
        )),
        Ok(output) => Ok(version_of(&output)),
    }
}

// ---------------------------------------------------------------- Kiro

const KIRO_EFFORT: &[(&str, &[&str], &str)] = &[
    ("claude-fable-5.1", CLAUDE_EFFORT, "high"),
    ("claude-opus-5.5", CLAUDE_EFFORT, "medium"),
    ("claude-opus-5", CLAUDE_EFFORT, "high"),
    ("claude-opus-4.8", CLAUDE_EFFORT, "high"),
    ("claude-opus-4.7", CLAUDE_EFFORT, "xhigh"),
    ("claude-opus-4.6", CLAUDE_4_6_EFFORT, "high"),
    ("claude-sonnet-5.5", CLAUDE_EFFORT, "high"),
    ("claude-sonnet-5", CLAUDE_EFFORT, "high"),
    ("claude-sonnet-4.6", CLAUDE_4_6_EFFORT, "high"),
    ("gpt-5.6-sol", GPT_5_6_EFFORT, "high"),
    ("gpt-5.6-terra", GPT_5_6_EFFORT, "high"),
    ("gpt-5.6-luna", GPT_5_6_EFFORT, "high"),
    ("kimi-k3", KIMI_K3_EFFORT, "max"),
];
const CLAUDE_EFFORT: &[&str] = &["low", "medium", "high", "xhigh", "max"];
const CLAUDE_4_6_EFFORT: &[&str] = &["low", "medium", "high", "max"];
const GPT_5_6_EFFORT: &[&str] = &["none", "low", "medium", "high", "xhigh", "max"];
const KIMI_K3_EFFORT: &[&str] = &["low", "high", "max"];

fn effort_label(level: &str) -> &str {
    match level {
        "none" => "None",
        "low" => "Low",
        "medium" => "Medium",
        "high" => "High",
        "xhigh" => "Extra High",
        "max" => "Max",
        other => other,
    }
}

/// `kiroModelCapabilities`.
fn kiro_model_capabilities(model_id: &str) -> Value {
    let Some((_, levels, default)) = KIRO_EFFORT.iter().find(|(id, _, _)| *id == model_id) else {
        return json!({"optionDescriptors": []});
    };
    let options: Vec<Value> = levels
        .iter()
        .map(|level| {
            let mut option = json!({"id": level, "label": effort_label(level)});
            if level == default {
                option["isDefault"] = json!(true);
            }
            option
        })
        .collect();
    json!({"optionDescriptors": [{"id": "reasoningEffort", "label": "Reasoning", "type": "select",
        "options": options, "currentValue": default}]})
}

/// `kiroAuthFromWhoami`.
fn kiro_auth(output: Option<&Output>, env: &[(String, String)]) -> Value {
    let Some(output) = output else {
        return json!({"status": "unknown"});
    };
    if output.code != 0 {
        return if output.stdout.contains("\"account\":null") {
            json!({"status": "unauthenticated"})
        } else {
            json!({"status": "unknown"})
        };
    }
    let first = output
        .stdout
        .trim_start()
        .lines()
        .next()
        .unwrap_or("")
        .trim();
    let account: Value = serde_json::from_str(first).unwrap_or(Value::Null);
    let api_key = env_var(env, "KIRO_API_KEY").is_some_and(|key| !key.trim().is_empty());
    if account["accountType"] == "ApiKey" || api_key {
        return json!({"status": "authenticated", "type": "api_key", "label": "Kiro API key"});
    }
    let mut auth = json!({"status": "authenticated", "label": "Kiro account"});
    if let Some(email) = non_empty(account["email"].as_str()) {
        auth["email"] = json!(email);
    }
    auth
}

/// `kiroModelsFromList`.
fn kiro_models_from_list(output: Option<&Output>) -> Option<Vec<Value>> {
    let output = output.filter(|output| output.code == 0)?;
    let list: Value = serde_json::from_str(output.stdout.trim()).ok()?;
    let models = list["models"]
        .as_array()
        .filter(|models| !models.is_empty())?;
    if models
        .iter()
        .any(|model| model["model_id"].as_str().is_none())
    {
        return None;
    }
    let default_id = list["default_model"].as_str().unwrap_or("auto");
    let listed_default = models
        .iter()
        .position(|model| model["model_id"] == default_id);
    let default_name = listed_default.map_or("Kiro default".to_owned(), |index| {
        let model = &models[index];
        model["model_name"]
            .as_str()
            .or(model["model_id"].as_str())
            .unwrap_or_default()
            .to_owned()
    });
    let default_model = json!({"slug": "default", "name": default_name, "aliases": [default_id],
        "isCustom": false, "isDefault": true, "capabilities": {"optionDescriptors": []}});
    let mut out: Vec<Value> = models
        .iter()
        .enumerate()
        .map(|(index, model)| {
            if Some(index) == listed_default {
                return default_model.clone();
            }
            let id = model["model_id"].as_str().unwrap_or_default();
            json!({"slug": id, "name": model["model_name"].as_str().unwrap_or(id),
                "isCustom": false, "capabilities": kiro_model_capabilities(id)})
        })
        .collect();
    if listed_default.is_none() {
        out.insert(0, default_model);
    }
    Some(out)
}

/// `kiroAgentDescriptor` over a `_kiro/config/template` result.
fn kiro_agent_descriptor(template: &Value) -> Option<Value> {
    let mode = template["configOptions"]
        .as_array()?
        .iter()
        .find(|option| option["id"] == "mode" && option["type"] == "select")?;
    let default_agent = mode["currentValue"].as_str();
    let choices: Vec<Value> = mode["options"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|choice| {
            let id = choice["value"].as_str()?.trim();
            if id.is_empty() {
                return None;
            }
            let name = choice["name"].as_str().unwrap_or_default().trim();
            let mut entry = json!({"id": id, "label": if name.is_empty() { id } else { name }});
            if let Some(description) = non_empty(choice["description"].as_str()) {
                entry["description"] = json!(description);
            }
            if Some(id) == default_agent {
                entry["isDefault"] = json!(true);
            }
            Some(entry)
        })
        .collect();
    if choices.len() < 2 {
        return None;
    }
    let mut descriptor = json!({"id": "mode", "label": "Agent", "type": "select"});
    let has_default = choices.iter().any(|choice| choice["isDefault"] == true);
    descriptor["options"] = Value::Array(choices);
    if let (Some(default), true) = (default_agent, has_default) {
        descriptor["currentValue"] = json!(default);
    }
    Some(descriptor)
}

/// `probeKiroAgents`: `initialize` and `_kiro/config/template`, no session.
async fn probe_kiro_agents(
    instance: &Value,
    env: &[(String, String)],
    cwd: &Path,
) -> Option<Value> {
    let flavor = Flavor::for_instance("kiro", "kiro", instance).ok()?;
    let (client, _inbound) = AcpClient::spawn_with(&Spawn {
        command: &flavor.command,
        args: &flavor.args,
        cwd,
        env: env.to_vec(),
        env_remove: Vec::new(),
        clean_env: false,
        watch: None,
        jsonrpc_member: true,
        log_label: "kiro probe",
        agent: Some(Agent::named("acp")),
    })
    .await
    .ok()?;
    let result = tokio::time::timeout(probe_limit(env, "KIRO", AUTH_TIMEOUT), async {
        client
            .request(
                "initialize",
                // `makeKiroAcpRuntime` without elicitation or Kiro's hook `_meta`.
                acp_flavor::initialize_params(
                    json!({"fs": {"readTextFile": false, "writeTextFile": false},
                        "terminal": false, "session": {"notices": {}, "compaction": {}}}),
                    json!({"name": "t3-code-provider-probe", "version": "0.0.0"}),
                ),
            )
            .await
            .ok()?;
        client
            .request("_kiro/config/template", json!({}))
            .await
            .ok()
    })
    .await
    .ok()
    .flatten();
    client.kill().await;
    kiro_agent_descriptor(&result?)
}

/// `kiroModels`: every model carries the agent picker.
fn kiro_models(listed: Option<Vec<Value>>, agents: Option<&Value>) -> Vec<Value> {
    let models = listed.unwrap_or_else(|| {
        vec![
            json!({"slug": "default", "name": "Kiro default", "isCustom": false,
            "capabilities": {"optionDescriptors": []}}),
        ]
    });
    let Some(agents) = agents else {
        return models;
    };
    models
        .into_iter()
        .map(|mut model| {
            let descriptors = model["capabilities"]["optionDescriptors"]
                .as_array()
                .cloned()
                .unwrap_or_default();
            if !descriptors.iter().any(|d| d["id"] == agents["id"]) {
                let mut descriptors = descriptors;
                descriptors.push(agents.clone());
                model["capabilities"] = json!({"optionDescriptors": descriptors});
            }
            model
        })
        .collect()
}

pub async fn probe_kiro(instance: &Value, cwd: &Path) -> Value {
    let binary = binary(instance, "kiro-cli");
    let env = probe_env(instance);
    let finish = |mut fields: Value, models: Vec<Value>| {
        // Kiro updates itself in the background, so T3 offers no one-click update.
        fields["versionAdvisory"] = version_advisory(fields["version"].as_str(), None, None, None);
        fields["models"] = Value::Array(models);
        fields["slashCommands"] = json!([{"name": "compact",
            "description": "Summarize the conversation and reduce context usage"}]);
        fields["skills"] = json!([]);
        fields
    };
    let version = match check_version(
        "KIRO",
        &binary,
        &env,
        "Kiro CLI (`kiro-cli`) is not installed or not on PATH.",
        "Failed to run `kiro-cli --version`.",
        "Kiro CLI is installed but failed to run.",
    )
    .await
    {
        Ok(version) => version,
        Err(fields) => return finish(fields, kiro_models(None, None)),
    };
    let limit = probe_limit(&env, "KIRO", AUTH_TIMEOUT);
    let whoami = run(&binary, &["whoami", "--format", "json"], &env, limit)
        .await
        .ok();
    let auth = kiro_auth(whoami.as_ref(), &env);
    if auth["status"] == "unauthenticated" {
        return finish(
            with_message(
                probe(true, version, "error", auth),
                "Kiro CLI is installed but not signed in. Run `kiro-cli login`.",
            ),
            kiro_models(None, None),
        );
    }
    let authenticated = auth["status"] == "authenticated";
    let (listed, agents) = if authenticated {
        let list = async {
            let output = run(
                &binary,
                &["chat", "--list-models", "--format", "json"],
                &env,
                limit,
            )
            .await
            .ok();
            kiro_models_from_list(output.as_ref())
        };
        tokio::join!(list, probe_kiro_agents(instance, &env, cwd))
    } else {
        (None, None)
    };
    let fields = if authenticated {
        probe(true, version, "ready", auth)
    } else {
        with_message(
            probe(true, version, "warning", auth),
            "Could not confirm the Kiro sign-in. Run `kiro-cli whoami` to check.",
        )
    };
    finish(fields, kiro_models(listed, agents.as_ref()))
}

// ---------------------------------------------------------------- fx

/// fx's built-in backends, in the order its `provider` option lists them.
const FX_BACKENDS: &[(&str, &str, &str)] = &[
    ("gateway", "Vercel AI Gateway", "fx login"),
    ("google", "Google", "fx login google"),
    ("codex", "Codex subscription", "fx login codex"),
    ("grok", "Grok subscription", "fx login grok"),
];

struct FxBackend {
    id: String,
    name: String,
    signed_in: Option<bool>,
    sign_in_hint: String,
    models: Option<Vec<String>>,
}

/// `fxAuth`.
fn fx_auth(auth: Option<&str>) -> Value {
    match non_empty(auth) {
        None => json!({"status": "unknown"}),
        Some("missing") => json!({"status": "unauthenticated"}),
        Some(method) => json!({"status": "authenticated", "label": method}),
    }
}

fn fx_status(output: Option<Output>) -> Option<Value> {
    let output = output.filter(|output| output.code == 0)?;
    serde_json::from_str::<Value>(&output.stdout)
        .ok()
        .filter(Value::is_object)
}

/// `fxStatusBackend`.
fn fx_status_backend(model_source: Option<&str>) -> String {
    match non_empty(model_source) {
        None => "gateway".to_owned(),
        Some(source) => FX_BACKENDS
            .iter()
            .find(|(_, name, _)| *name == source)
            .map_or(source, |(id, _, _)| id)
            .to_owned(),
    }
}

/// `readFxConfiguredBackends`: the `providers` keys of fx's profile settings.
fn fx_configured_backends(env: &[(String, String)]) -> Vec<String> {
    let profile = env_var(env, "FX_HOME")
        .map(|home| home.trim().to_owned())
        .filter(|home| !home.is_empty())
        .or_else(|| {
            env_var(env, "HOME")
                .map(|home| home.trim().to_owned())
                .filter(|home| !home.is_empty())
                .map(|home| format!("{home}/.fx"))
        });
    let Some(profile) = profile else {
        return Vec::new();
    };
    let text =
        std::fs::read_to_string(Path::new(&profile).join("settings.json")).unwrap_or_default();
    let settings: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
    settings["providers"]
        .as_object()
        .into_iter()
        .flat_map(|providers| providers.keys())
        .filter(|id| {
            let mut chars = id.chars();
            chars.next().is_some_and(|c| c.is_ascii_alphabetic())
                && chars.all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
                && !FX_BACKENDS
                    .iter()
                    .any(|(builtin, _, _)| *builtin == id.to_lowercase())
        })
        .cloned()
        .collect()
}

/// `probeFxBackend`.
async fn probe_fx_backend(
    binary: &str,
    env: &[(String, String)],
    id: &str,
    name: &str,
    login: Option<&str>,
) -> Option<FxBackend> {
    let mut env = env.to_vec();
    env.push(("FX_PROVIDER".to_owned(), id.to_owned()));
    env.push(("FX_MODEL".to_owned(), "default".to_owned()));
    let limit = probe_limit(&env, "FX", AUTH_TIMEOUT);
    let output = run(binary, &["status", "--json"], &env, limit).await.ok();
    if let Some(output) = &output
        && output.code != 0
    {
        let text = format!("{}\n{}", output.stdout, output.stderr).to_lowercase();
        if text.contains("unknown provider") || text.contains("unknown configured provider") {
            return None;
        }
    }
    let status = fx_status(output);
    let auth = fx_auth(status.as_ref().and_then(|s| s["auth"].as_str()));
    let signed_in = match auth["status"].as_str() {
        Some("unknown") => None,
        other => Some(other == Some("authenticated")),
    };
    let models = if signed_in == Some(false) {
        None
    } else {
        run(binary, &["models", "--json"], &env, limit)
            .await
            .ok()
            .filter(|output| output.code == 0)
            .and_then(|output| serde_json::from_str::<Value>(&output.stdout).ok())
            .and_then(|models| {
                let ids = models["ids"].as_array()?;
                ids.iter()
                    .map(|id| id.as_str().map(str::to_owned))
                    .collect::<Option<Vec<_>>>()
            })
            .map(|ids| {
                ids.iter()
                    .filter_map(|id| non_empty(Some(id)).map(str::to_owned))
                    .collect()
            })
    };
    let sign_in_hint = match login {
        Some(login) => format!("Signed out. Run `{login}` on this machine."),
        None => non_empty(status.as_ref().and_then(|s| s["auth_help"].as_str()))
            .unwrap_or("fx has no credential for this backend.")
            .to_owned(),
    };
    Some(FxBackend {
        id: id.to_owned(),
        name: name.to_owned(),
        signed_in,
        sign_in_hint,
        models,
    })
}

/// `FX_EFFORT_OPTION_DESCRIPTOR` as a model capability.
fn fx_capabilities() -> Value {
    let options: Vec<Value> = [
        ("auto", "Auto"),
        ("low", "Low"),
        ("medium", "Medium"),
        ("high", "High"),
        ("xhigh", "Extra High"),
        ("max", "Max"),
    ]
    .iter()
    .map(|(id, label)| {
        let mut option = json!({"id": id, "label": label});
        if *id == "medium" {
            option["isDefault"] = json!(true);
        }
        option
    })
    .collect();
    json!({"optionDescriptors": [{"id": "effort", "label": "Effort", "type": "select",
        "options": options}]})
}

/// `fxModels`.
fn fx_models(default_model: Option<&str>, backends: &[FxBackend]) -> Vec<Value> {
    let mut models = vec![json!({"slug": "default",
        "name": default_model.map_or("Default".to_owned(), |model| format!("Default ({model})")),
        "isCustom": false, "isDefault": true, "capabilities": fx_capabilities()})];
    for backend in backends {
        if backend.signed_in == Some(false) {
            continue;
        }
        let mut seen = std::collections::HashSet::new();
        for id in backend.models.iter().flatten() {
            if seen.insert(id.clone()) {
                models.push(json!({"slug": format!("{}:{id}", backend.id), "name": id,
                    "subProvider": backend.name, "isCustom": false,
                    "capabilities": fx_capabilities()}));
            }
        }
    }
    models
}

fn fx_snapshot(mut fields: Value, models: Vec<Value>, backends: &[FxBackend], full: bool) -> Value {
    let mut modes = vec!["approval-required", "auto"];
    if full {
        modes.push("full-access");
    }
    fields["supportedRuntimeModes"] = json!(modes);
    fields["models"] = Value::Array(models);
    fields["slashCommands"] = json!([]);
    fields["skills"] = json!([]);
    if !backends.is_empty() {
        fields["subProviders"] = backends
            .iter()
            .map(|backend| {
                if backend.signed_in == Some(false) {
                    json!({"name": backend.name, "unavailableReason": backend.sign_in_hint})
                } else {
                    json!({"name": backend.name})
                }
            })
            .collect();
    }
    fields["supportsTextGeneration"] = json!(false);
    fields
}

pub async fn probe_fx(instance: &Value, _cwd: &Path) -> Value {
    let binary = binary(instance, "fx");
    let env = probe_env(instance);
    let version = match check_version(
        "FX",
        &binary,
        &env,
        "fx is not installed or not on PATH.",
        "Failed to run `fx --version`.",
        "fx is installed but failed to run.",
    )
    .await
    {
        Ok(version) => version,
        Err(mut fields) => {
            let installed = fields["installed"] == true;
            fields["versionAdvisory"] = fx_version_advisory(&binary, None, installed).await;
            return fx_snapshot(fields, fx_models(None, &[]), &[], false);
        }
    };
    let status = fx_status(
        run(
            &binary,
            &["status", "--json"],
            &env,
            probe_limit(&env, "FX", AUTH_TIMEOUT),
        )
        .await
        .ok(),
    );
    let mut candidates: Vec<(String, String, Option<String>)> = FX_BACKENDS
        .iter()
        .map(|(id, name, login)| {
            (
                (*id).to_owned(),
                (*name).to_owned(),
                Some((*login).to_owned()),
            )
        })
        .collect();
    candidates.extend(
        fx_configured_backends(&acp_flavor::instance_env(instance))
            .into_iter()
            .map(|id| (id.clone(), id, None)),
    );
    let backends: Vec<FxBackend> = futures_util::future::join_all(
        candidates
            .iter()
            .map(|(id, name, login)| probe_fx_backend(&binary, &env, id, name, login.as_deref())),
    )
    .await
    .into_iter()
    .flatten()
    .collect();
    let status_field = |key: &str| status.as_ref().and_then(|s| s[key].as_str());
    let default_model = non_empty(status_field("model"));
    let default_backend_id = fx_status_backend(status_field("model_source"));
    let default_backend = backends.iter().find(|b| b.id == default_backend_id);
    let listed: Vec<&FxBackend> = backends
        .iter()
        .filter(|b| b.signed_in != Some(false))
        .collect();
    let listing_failed = listed.is_empty() || listed.iter().any(|b| b.models.is_none());
    let signed_in = backends.iter().find(|b| b.signed_in == Some(true));
    let status_auth = fx_auth(status_field("auth"));
    let auth = match signed_in {
        Some(backend) if status_auth["status"] != "authenticated" => {
            json!({"status": "authenticated", "label": backend.name})
        }
        _ => status_auth,
    };
    let fields = if auth["status"] == "unauthenticated" {
        with_message(
            probe(true, version, "error", auth),
            "Run `fx login` to sign in.",
        )
    } else if auth["status"] == "unknown" {
        with_message(
            probe(true, version, "warning", auth),
            "fx is installed but login state could not be determined.",
        )
    } else if let Some(backend) = default_backend.filter(|b| b.signed_in == Some(false)) {
        with_message(
            probe(true, version, "warning", auth),
            &format!(
                "fx's default backend, {}, is signed out. Pick a model on another backend or sign in.",
                backend.name
            ),
        )
    } else if listing_failed {
        with_message(
            probe(true, version, "warning", auth),
            "fx is installed but model listing failed. Model options may be incomplete.",
        )
    } else {
        probe(true, version, "ready", auth)
    };
    let full = status.as_ref().is_some_and(|status| {
        status["modes"]
            .as_array()
            .is_some_and(|modes| modes.iter().any(|mode| mode["id"] == "full-access"))
    });
    let mut fields = fields;
    fields["versionAdvisory"] = fx_version_advisory(
        &binary,
        fields["version"].as_str().map(str::to_owned).as_deref(),
        true,
    )
    .await;
    fx_snapshot(fields, fx_models(default_model, &backends), &backends, full)
}

// ---------------------------------------------------------------- version advisories

/// `quoteShellWord` for a POSIX shell.
pub(super) fn quote_shell_word(word: &str) -> String {
    if !word.is_empty()
        && word
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "_/.:@%+=,-".contains(c))
    {
        word.to_owned()
    } else {
        format!("'{}'", word.replace('\'', r"'\''"))
    }
}

/// `createProviderVersionAdvisory` (`deriveVersionAdvisory` with semver order).
pub(super) fn version_advisory(
    current: Option<&str>,
    latest: Option<&str>,
    update_command: Option<&str>,
    install_path: Option<&str>,
) -> Value {
    let (status, message) = match (current, latest) {
        (Some(current), Some(latest)) if compare_versions(current, latest).is_lt() => {
            let message = if update_command.is_none() {
                match install_path {
                    Some(path) => format!(
                        "Version {latest} is out. T3 Code runs {path}; update it with the app or tool that installed it."
                    ),
                    None => format!(
                        "Version {latest} is out. Update it with the app or tool that installed it."
                    ),
                }
            } else {
                "Install the update now or review provider settings.".to_owned()
            };
            ("behind_latest", json!(message))
        }
        (Some(_), Some(_)) => ("current", Value::Null),
        _ => ("unknown", Value::Null),
    };
    json!({"status": status, "currentVersion": current, "latestVersion": latest,
        "updateCommand": update_command, "canUpdate": update_command.is_some(),
        "canInstallVersion": false, "checkedAt": crate::time::now_iso(), "message": message})
}

pub(super) fn compare_versions(left: &str, right: &str) -> std::cmp::Ordering {
    let parse = |text: &str| -> Option<(u64, u64, u64)> {
        let core = text
            .trim()
            .trim_start_matches('v')
            .split(['-', '+'])
            .next()?;
        let mut parts = core.split('.').map(|p| p.parse::<u64>().ok());
        Some((parts.next()??, parts.next()??, parts.next()??))
    };
    // Muse builds (`1.4.28-R10562.1`) order by their revision within one release.
    let revision = |text: &str| -> Option<(u64, u64)> {
        let (_, rest) = text.split_once("-R")?;
        let mut parts = rest.split('.');
        let major = parts.next()?.parse().ok()?;
        Some((major, parts.next().map_or(Some(0), |p| p.parse().ok())?))
    };
    match (parse(left), parse(right)) {
        (Some(l), Some(r)) => l
            .cmp(&r)
            .then_with(|| match (revision(left), revision(right)) {
                (Some(l), Some(r)) => l.cmp(&r),
                _ => std::cmp::Ordering::Equal,
            }),
        _ => left.cmp(right),
    }
}

/// The executable a bare command name resolves to on `PATH`.
pub(super) fn resolve_command(binary: &str) -> Option<std::path::PathBuf> {
    if binary.contains('/') {
        return Some(std::path::PathBuf::from(binary)).filter(|path| path.is_file());
    }
    std::env::split_paths(&std::env::var_os("PATH")?)
        .map(|dir| dir.join(binary))
        .find(|candidate| candidate.is_file())
}

/// `fetchLatestFxVersion`: the stable release `fx upgrade` installs.
async fn latest_fx_version() -> Option<String> {
    let client = crate::http_client::builder()
        .timeout(Duration::from_secs(4))
        .build()
        .ok()?;
    let response = client
        .get("https://releases.fx.sh/latest.txt")
        .send()
        .await
        .ok()?;
    if !response.status().is_success() {
        return None;
    }
    let body = response.text().await.ok()?;
    let body = body.trim();
    let version = body.strip_prefix('v').unwrap_or(body);
    let parts: Vec<&str> = version.split('.').collect();
    (parts.len() == 3
        && parts
            .iter()
            .all(|p| !p.is_empty() && p.chars().all(|c| c.is_ascii_digit())))
    .then(|| version.to_owned())
}

/// `makeFxMaintenance` + `enrichProviderSnapshotWithVersionAdvisory`: `fx upgrade` updates an
/// install no package manager owns; Nix, Homebrew and mise installs stay manual.
async fn fx_version_advisory(binary: &str, version: Option<&str>, installed: bool) -> Value {
    let resolved = resolve_command(binary);
    let real = resolved
        .as_ref()
        .and_then(|path| std::fs::canonicalize(path).ok());
    let real_text = real.as_ref().map(|path| path.display().to_string());
    let owned_by = |marker: &str| {
        [resolved.as_ref(), real.as_ref()]
            .iter()
            .flatten()
            .any(|path| path.display().to_string().contains(marker))
    };
    let mise = owned_by("/mise/installs/");
    let manual = owned_by("/nix/store/")
        || owned_by("/Cellar/")
        || owned_by("/home/linuxbrew/")
        || owned_by("/opt/homebrew/")
        || mise;
    let update_command = match (&resolved, manual) {
        (Some(path), false) => Some(format!(
            "{} upgrade",
            quote_shell_word(&path.display().to_string())
        )),
        _ => None,
    };
    let latest = if installed && version.is_some() && (update_command.is_some() || mise) {
        latest_fx_version().await
    } else {
        None
    };
    let install_path = if manual { real_text.as_deref() } else { None };
    version_advisory(
        version,
        latest.as_deref(),
        update_command.as_deref(),
        install_path,
    )
}
