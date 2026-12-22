//! Text generation for thread titles (`TextGeneration.generateThreadTitle`): a model API from
//! settings `textGenerators`, else the selected provider instance's CLI (`codex exec`,
//! `claude -p`), falling back to another installed instance when the selection cannot run.

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use serde_json::{Map, Value, json};
use tokio::io::AsyncWriteExt;

use super::{Providers, codex_launch};
use crate::orchestration::str_field;
use crate::orchestration::title_prompt::{self, OUTPUT_SCHEMA};
use crate::server_config::read_settings;

const CLI_TIMEOUT: Duration = Duration::from_secs(180);
const MCP_LIST_TIMEOUT: Duration = Duration::from_secs(10);
const GENERATE_TIMEOUT: Duration = Duration::from_secs(120);
/// `TEXT_GENERATION_FALLBACK_DRIVERS`, in fallback order.
const FALLBACK_DRIVERS: &[&str] = &["codex", "claudeAgent", "cursor", "muse", "pi", "opencode"];
const CODEX_NO_PLUGIN_ARGS: &[&str] = &[
    "--config",
    "features.connectors=false",
    "--config",
    "features.plugins=false",
    "--config",
    "features.apps=false",
];
const NO_SESSION_PERSISTENCE: &str = "--no-session-persistence";

/// A title request, its prompt already built.
pub struct TitleRequest {
    pub cwd: String,
    pub prompt: String,
    pub selection: Value,
    pub project_id: String,
}

/// One text generation request (`TextGenerationOperations.Request`): the prompt, the JSON schema
/// of the reply and a check that a decoded reply has the schema's shape.
pub struct TextRequest {
    /// `TextGenerationOperations.Operation`, such as `generateCommitMessage`.
    pub operation: &'static str,
    pub cwd: String,
    pub prompt: String,
    /// The output schema as JSON Schema text (`toJsonSchemaObject`).
    pub schema: String,
    pub accepts: fn(&Value) -> bool,
    pub selection: Value,
    pub project_id: String,
}

/// A `TextGenerationError`: its detail and, for model API failures, its cause.
pub struct GenError {
    pub detail: String,
    pub cause: Option<Value>,
}

impl From<String> for GenError {
    fn from(detail: String) -> Self {
        Self {
            detail,
            cause: None,
        }
    }
}

/// The output schema of `buildBranchNamePrompt`.
pub const BRANCH_SCHEMA: &str = r#"{"type":"object","properties":{"branch":{"type":"string"}},"required":["branch"],"additionalProperties":false}"#;

/// `CODEX_THREAD_SOURCE`: Codex's own feature names for its ephemeral threads.
fn codex_thread_source(operation: &str) -> &'static str {
    match operation {
        "generateCommitMessage" => "commit_message",
        "generatePrContent" => "pr_content",
        "generateBranchName" => "branch_name",
        "generateReviewGuide" => "review_guide",
        "generateTranscriptionPostProcessing" => "transcription_post_processing",
        _ => "thread_title",
    }
}

/// `DEFAULT_TEXT_GENERATION_MODEL_BY_PROVIDER` / `DEFAULT_MODEL_BY_PROVIDER`.
fn default_text_model(driver: &str) -> &'static str {
    match driver {
        "antigravity" => "antigravity-default",
        "claudeAgent" => "claude-haiku-5-5",
        "cursor" => "composer-2.5",
        "opencode" => "opencode/big-pickle",
        "fx" | "kiro" => "default",
        _ => "gpt-6-luna",
    }
}

fn option<'a>(selection: &'a Value, id: &str) -> Option<&'a Value> {
    selection["options"]
        .as_array()?
        .iter()
        .find(|option| option["id"] == id)
        .map(|option| &option["value"])
}

/// `resolveProjectProviderInstanceEnabled`: a project may turn an instance off.
fn enabled_for_project(settings: &Map<String, Value>, project_id: &str, instance: &str) -> bool {
    settings
        .get("projectSettingsOverrides")
        .and_then(|overrides| overrides.get(project_id))
        .and_then(|overrides| overrides.get("providerInstances"))
        .and_then(|instances| instances.get(instance))
        .and_then(|instance| instance.get("enabled"))
        .and_then(Value::as_bool)
        .unwrap_or(true)
}

fn model_supports_text(provider: &Value, model: &str) -> bool {
    provider["models"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|candidate| str_field(candidate, "slug") == Some(model))
        .is_none_or(|candidate| candidate["supportsTextGeneration"] != json!(false))
}

impl Providers {
    /// `TextGeneration.generateThreadTitle`; `Err` is the `TextGenerationError` detail.
    pub async fn generate_thread_title(
        &self,
        request: TitleRequest,
    ) -> Result<(String, bool), String> {
        let reply = self
            .generate(TextRequest {
                operation: "generateThreadTitle",
                cwd: request.cwd,
                prompt: request.prompt,
                schema: OUTPUT_SCHEMA.to_owned(),
                accepts: |value| title_prompt::decode_reply(value).is_some(),
                selection: request.selection,
                project_id: request.project_id,
            })
            .await?;
        title_prompt::decode_reply(&reply)
            .ok_or_else(|| "The model returned invalid structured output.".to_owned())
    }

    /// `TextGeneration.generate`: the selected instance, else a usable fallback; `Err` is the
    /// `TextGenerationError` detail. The reply is the decoded JSON object.
    pub async fn generate(&self, request: TextRequest) -> Result<Value, String> {
        self.generate_detailed(request)
            .await
            .map_err(|error| error.detail)
    }

    /// [`Self::generate`] with the error's `cause` as `TextGenerationError` carries it.
    pub async fn generate_detailed(&self, request: TextRequest) -> Result<Value, GenError> {
        let config = &self.engine.config;
        let instance = str_field(&request.selection, "instanceId")
            .unwrap_or_default()
            .to_owned();
        // A model API needs no provider snapshot, so it does not wait for the first probe.
        if let Some(generator) = read_settings(&config.settings_path())
            .get("textGenerators")
            .and_then(|generators| generators.get(&instance))
        {
            return generate_with_api(generator, &request).await;
        }
        // The selection is checked against the provider snapshots, which the first probe round
        // writes shortly after startup.
        let mut rounds = self.status.subscribe();
        if *rounds.borrow() == 0 {
            let _ = tokio::time::timeout(Duration::from_secs(30), rounds.changed()).await;
        }
        let settings = read_settings(&config.settings_path());
        let snapshots = crate::server_config::read_providers(&config.caches_dir(), &settings);
        let selected = snapshots
            .iter()
            .find(|provider| str_field(provider, "instanceId") == Some(instance.as_str()));
        let model = str_field(&request.selection, "model").unwrap_or_default();
        let selected_disabled = selected.is_some_and(|p| p["enabled"] == json!(false));
        let unusable = selected_disabled
            || selected.is_some_and(|p| {
                p["enabled"] == json!(true)
                    && (p["supportsTextGeneration"] == json!(false)
                        || !model_supports_text(p, model)
                        || (p["status"] == "error"
                            && (p["installed"] != json!(true)
                                || p["auth"]["status"] == "unauthenticated")))
            });
        let mut selection = request.selection.clone();
        if unusable {
            let usable = |instance_id: &str, model: &str| {
                snapshots
                    .iter()
                    .find(|p| str_field(p, "instanceId") == Some(instance_id))
                    .is_some_and(|p| {
                        p["enabled"] == json!(true)
                            && enabled_for_project(&settings, &request.project_id, instance_id)
                            && p["installed"] == json!(true)
                            && p["auth"]["status"] != "unauthenticated"
                            && p["status"] != "error"
                            && p["availability"] != "unavailable"
                            && p["supportsTextGeneration"] != json!(false)
                            && model_supports_text(p, model)
                    })
            };
            let mut candidates: Vec<(String, String)> = FALLBACK_DRIVERS
                .iter()
                .map(|driver| ((*driver).to_owned(), (*driver).to_owned()))
                .collect();
            for (id, instance) in settings
                .get("providerInstances")
                .and_then(Value::as_object)
                .into_iter()
                .flatten()
            {
                let driver = str_field(instance, "driver").unwrap_or(id);
                if FALLBACK_DRIVERS.contains(&driver) {
                    candidates.push((id.clone(), driver.to_owned()));
                }
            }
            let pick = |same_instance: bool| {
                candidates.iter().find_map(|(id, driver)| {
                    let configured = settings
                        .get("providerInstances")
                        .and_then(|instances| instances.get(id));
                    if configured
                        .and_then(|i| str_field(i, "driver"))
                        .is_some_and(|d| d != driver)
                    {
                        return None;
                    }
                    let candidate_model = default_text_model(driver);
                    let differs = if same_instance {
                        candidate_model != model
                    } else {
                        *id != instance
                    };
                    (differs && usable(id, candidate_model))
                        .then(|| json!({"instanceId": id, "model": candidate_model}))
                })
            };
            if let Some(fallback) = pick(false).or_else(|| pick(true)) {
                selection = fallback;
            }
        }
        let chosen = str_field(&selection, "instanceId")
            .unwrap_or_default()
            .to_owned();
        if selected_disabled && chosen == instance {
            return Err(GenError::from("No text generation provider is available. Enable a provider that can generate text in Settings → Providers.".to_owned()));
        }
        let driver = crate::orchestration::commands::instance_driver(&settings, &chosen);
        let entry = super::instance_entry(&self.engine.config, &chosen);
        match driver.as_str() {
            "codex" => {
                let snapshot = super::status::cached_snapshot(&config.caches_dir(), &chosen);
                run_codex(&entry, snapshot.as_ref(), &selection, &request)
                    .await
                    .map_err(GenError::from)
            }
            "claudeAgent" => {
                // One fixed folder for titles: Claude Code keeps a projects entry per cwd.
                let directory = if request.operation == "generateThreadTitle" {
                    config.caches_dir().join("claude-title")
                } else {
                    PathBuf::from(&request.cwd)
                };
                run_claude(&entry, &directory, &selection, &request)
                    .await
                    .map_err(GenError::from)
            }
            "opencode" => {
                let launch =
                    super::status_opencode::launch_of(&entry, &super::opencode::host_cwd());
                let text =
                    super::opencode_text::generate(&chosen, &launch, &selection, &request).await?;
                serde_json::from_str::<Value>(&extract_json_object(&text))
                    .ok()
                    .filter(request.accepts)
                    .ok_or_else(|| {
                        "OpenCode returned invalid structured output."
                            .to_owned()
                            .into()
                    })
            }
            other => Err(GenError::from(format!(
                "Text generation with {other} is not supported by this server yet."
            ))),
        }
    }
}

/// A one-shot CLI run: stdout, stderr and the exit code, or the spawn failure.
async fn run_cli(
    binary: &str,
    args: &[String],
    cwd: &Path,
    env: &[(String, String)],
    stdin: &str,
    timeout: Duration,
) -> Result<Option<(String, String, i32)>, std::io::Error> {
    let mut command = tokio::process::Command::new(binary);
    command
        .args(args)
        .current_dir(cwd)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    for (key, value) in env {
        command.env(key, value);
    }
    let mut child = command.spawn()?;
    if let Some(mut input) = child.stdin.take() {
        let text = stdin.to_owned();
        tokio::spawn(async move {
            let _ = input.write_all(text.as_bytes()).await;
            let _ = input.shutdown().await;
        });
    }
    match tokio::time::timeout(timeout, child.wait_with_output()).await {
        Err(_) => Ok(None),
        Ok(output) => {
            let output = output?;
            Ok(Some((
                String::from_utf8_lossy(&output.stdout).into_owned(),
                String::from_utf8_lossy(&output.stderr).into_owned(),
                output.status.code().unwrap_or(-1),
            )))
        }
    }
}

/// `normalizeCliError` for a process that could not start.
fn spawn_error(cli: &str, error: &std::io::Error, fallback: &str) -> String {
    if error.kind() == std::io::ErrorKind::NotFound {
        let mut label: Vec<char> = cli.chars().collect();
        if let Some(first) = label.first_mut() {
            *first = first.to_ascii_uppercase();
        }
        format!(
            "{} CLI (`{cli}`) is required but not available on PATH.",
            label.into_iter().collect::<String>()
        )
    } else {
        fallback.to_owned()
    }
}

fn temp_file(prefix: &str, content: &str) -> Result<(tempfile::TempDir, PathBuf), String> {
    let dir = tempfile::Builder::new()
        .prefix(&format!("t3code-{prefix}-{}-", std::process::id()))
        .tempdir()
        .map_err(|_| "Failed to write temp file".to_owned())?;
    let path = dir.path().join("file");
    std::fs::write(&path, content).map_err(|_| "Failed to write temp file".to_owned())?;
    let path = std::fs::canonicalize(&path).unwrap_or(path);
    Ok((dir, path))
}

fn semver_at_least(version: &str, minimum: (u64, u64, u64)) -> bool {
    let mut parts = version
        .trim_start_matches('v')
        .split(['.', '-', '+'])
        .map(str::parse::<u64>);
    match (parts.next(), parts.next(), parts.next()) {
        (Some(Ok(major)), Some(Ok(minor)), Some(Ok(patch))) => (major, minor, patch) >= minimum,
        _ => false,
    }
}

/// `CodexTextGeneration.runCodexJson`: `codex exec --ephemeral` with the output schema, every MCP
/// server, plugin, app and hook turned off.
async fn run_codex(
    instance: &Value,
    snapshot: Option<&Value>,
    selection: &Value,
    request: &TextRequest,
) -> Result<Value, String> {
    let config = &instance["config"];
    let binary = str_field(config, "binaryPath")
        .filter(|path| !path.is_empty())
        .unwrap_or("codex")
        .to_owned();
    let mut env = vec![(
        "CODEX_INTERNAL_ORIGINATOR_OVERRIDE".to_owned(),
        "T3 Code".to_owned(),
    )];
    for (key, value) in std::env::vars() {
        env.retain(|(known, _)| *known != key);
        env.push((key, value));
    }
    env.extend(super::acp_flavor::instance_env(instance));
    if let Some(home) = str_field(config, "homePath").filter(|path| !path.is_empty()) {
        env.push(("CODEX_HOME".into(), super::codex::expand_home(home)));
    }
    let cwd = PathBuf::from(&request.cwd);
    let list_failed =
        || "Codex could not list its MCP servers to turn them off for this request.".to_owned();
    let launch_args = codex_launch::configured_args(instance);
    let mut list_args = codex_launch::mcp_list_args(&launch_args);
    list_args.extend(CODEX_NO_PLUGIN_ARGS.iter().map(|a| (*a).to_owned()));
    list_args.extend(["mcp", "list", "--json"].map(str::to_owned));
    let listed = run_cli(&binary, &list_args, &cwd, &env, "", MCP_LIST_TIMEOUT)
        .await
        .map_err(|_| list_failed())?
        .ok_or_else(list_failed)?;
    if listed.2 != 0 {
        return Err(list_failed());
    }
    let servers: Vec<String> = serde_json::from_str::<Vec<Value>>(&listed.0)
        .map_err(|_| list_failed())?
        .iter()
        .filter(|server| server["enabled"] == json!(true))
        .filter_map(|server| str_field(server, "name").map(str::to_owned))
        .collect();
    let requested = str_field(selection, "model").unwrap_or_default();
    let models: Vec<&Value> = snapshot
        .and_then(|snapshot| snapshot["models"].as_array())
        .map(|models| models.iter().collect())
        .unwrap_or_default();
    let listed_models: Vec<&&Value> = models
        .iter()
        .filter(|m| m["isCustom"] != json!(true))
        .collect();
    let matched = models
        .iter()
        .any(|m| str_field(m, "slug") == Some(requested))
        .then_some(requested);
    let model = matched
        .or_else(|| {
            listed_models
                .iter()
                .find(|m| m["isDefault"] == json!(true))
                .and_then(|m| str_field(m, "slug"))
        })
        .or_else(|| {
            listed_models
                .iter()
                .find(|m| m["isLegacy"] != json!(true))
                .and_then(|m| str_field(m, "slug"))
        })
        .or_else(|| listed_models.first().and_then(|m| str_field(m, "slug")))
        .unwrap_or(requested)
        .to_owned();
    let fell_back = matched.is_none() && model != requested;
    let effort = if fell_back {
        None
    } else {
        option(selection, "reasoningEffort").and_then(Value::as_str)
    }
    .unwrap_or("low")
    .to_owned();
    let tier = if fell_back {
        None
    } else {
        option(selection, "serviceTier")
            .and_then(Value::as_str)
            .filter(|tier| *tier != "default")
    };
    let version = snapshot.and_then(|snapshot| {
        str_field(snapshot, "installedVersion").or_else(|| str_field(snapshot, "version"))
    });
    let (_schema_dir, schema_path) = temp_file("codex-schema", &request.schema)?;
    let (_output_dir, output_path) = temp_file("codex-output", "")?;
    let launch_args = codex_launch::exec_args(&launch_args);
    let takes_daybreak = codex_launch::takes_daybreak(&launch_args, &binary, &cwd, &env).await;
    let mut servers_off = Vec::new();
    if !servers.is_empty() {
        let table = servers
            .iter()
            .map(|name| {
                format!(
                    "{}={{enabled=false}}",
                    serde_json::to_string(name).unwrap_or_default()
                )
            })
            .collect::<Vec<_>>()
            .join(",");
        servers_off = vec!["--config".to_owned(), format!("mcp_servers={{{table}}}")];
    }
    let mut args = vec!["exec".to_owned()];
    args.extend(servers_off.iter().cloned());
    args.extend(launch_args.iter().cloned());
    args.extend(CODEX_NO_PLUGIN_ARGS.iter().map(|a| (*a).to_owned()));
    // A launch argument's own table replaces ours.
    let own_table = regex::Regex::new(r"\bmcp_servers\s*=")
        .is_ok_and(|table| launch_args.iter().any(|arg| table.is_match(arg)));
    if own_table {
        args.extend(servers_off);
    }
    for name in &servers {
        if !name.contains('.') && !name.contains('=') {
            args.extend([
                "--config".to_owned(),
                format!("mcp_servers.{name}.enabled=false"),
            ]);
        }
    }
    args.push("--ephemeral".into());
    if version.is_some_and(|version| semver_at_least(version, (0, 150, 0))) {
        args.extend([
            "--thread-source".to_owned(),
            codex_thread_source(request.operation).to_owned(),
        ]);
    }
    args.extend(["--skip-git-repo-check", "-s", "read-only", "--model"].map(str::to_owned));
    args.push(model);
    args.extend([
        "--config".to_owned(),
        format!("model_reasoning_effort=\"{effort}\""),
    ]);
    args.extend(
        [
            "--config",
            "features.codex_hooks=false",
            "--config",
            "features.hooks=false",
        ]
        .map(str::to_owned),
    );
    if takes_daybreak {
        args.extend(["--config", "daybreak=false"].map(str::to_owned));
    }
    if let Some(tier) = tier {
        args.extend(["--config".to_owned(), format!("service_tier=\"{tier}\"")]);
    }
    args.extend([
        "--output-schema".to_owned(),
        schema_path.display().to_string(),
        "--output-last-message".to_owned(),
        output_path.display().to_string(),
        "-".to_owned(),
    ]);
    let (stdout, stderr, code) = run_cli(&binary, &args, &cwd, &env, &request.prompt, CLI_TIMEOUT)
        .await
        .map_err(|error| spawn_error("codex", &error, "Failed to spawn Codex CLI process"))?
        .ok_or_else(|| "Codex CLI request timed out.".to_owned())?;
    if code != 0 {
        let detail = if stderr.trim().is_empty() {
            stdout.trim()
        } else {
            stderr.trim()
        };
        return Err(if detail.is_empty() {
            format!("Codex CLI command failed with code {code}.")
        } else {
            format!("Codex CLI command failed: {detail}")
        });
    }
    let output = std::fs::read_to_string(&output_path)
        .map_err(|_| "Failed to read Codex output file.".to_owned())?;
    serde_json::from_str::<Value>(&output)
        .ok()
        .filter(request.accepts)
        .ok_or_else(|| "Codex returned invalid structured output.".to_owned())
}

/// Claude reports JSON errors on stdout (`claudeErrorResult`).
fn claude_error_result(stdout: &str) -> Option<String> {
    let output: Value = serde_json::from_str(stdout).ok()?;
    let messages = match output {
        Value::Array(messages) => messages,
        other => vec![other],
    };
    messages
        .iter()
        .filter(|message| message["is_error"] == json!(true))
        .map(|message| {
            let text = match (
                message.get("result").and_then(Value::as_str),
                message["errors"].as_array(),
            ) {
                (Some(result), _) => result.to_owned(),
                (None, Some(errors)) => errors
                    .iter()
                    .filter_map(Value::as_str)
                    .filter(|error| !error.starts_with("[ede_diagnostic]"))
                    .collect::<Vec<_>>()
                    .join("\n"),
                (None, None) => String::new(),
            };
            text.trim().to_owned()
        })
        .rfind(|text| !text.is_empty())
}

/// `ClaudeTextGeneration.runClaudeJson`: `claude -p` with the output schema, no tools, no hooks,
/// in one fixed folder.
async fn run_claude(
    instance: &Value,
    directory: &Path,
    selection: &Value,
    request: &TextRequest,
) -> Result<Value, String> {
    std::fs::create_dir_all(directory)
        .map_err(|_| "Failed to create title directory".to_owned())?;
    let base = super::claude::launch_base(instance);
    let model = str_field(selection, "model").unwrap_or_default().to_owned();
    let effort = super::claude_catalog::effort(&model, &selection["options"]);
    let mut settings = json!({"disableAllHooks": true});
    if let Some(thinking) = option(selection, "thinking").and_then(Value::as_bool) {
        settings["alwaysThinkingEnabled"] = json!(thinking);
    }
    if option(selection, "fastMode") == Some(&json!(true)) {
        settings["fastMode"] = json!(true);
    }
    let managed = Path::new("/etc/claude-code/managed-mcp.json").exists();
    let args = |persistence: bool| {
        let mut args: Vec<String> = [
            "-p",
            "--output-format",
            "json",
            "--json-schema",
            &request.schema,
            "--model",
        ]
        .map(str::to_owned)
        .to_vec();
        args.push(model.clone());
        if let Some(effort) = &effort {
            args.extend(["--effort".to_owned(), effort.clone()]);
        }
        args.extend(["--settings".to_owned(), settings.to_string()]);
        args.extend(["--tools", "", "--disable-slash-commands"].map(str::to_owned));
        if persistence {
            args.push(NO_SESSION_PERSISTENCE.to_owned());
        }
        if !managed {
            args.push("--strict-mcp-config".to_owned());
        }
        args.extend(["--permission-mode", "dontAsk"].map(str::to_owned));
        args
    };
    let mut env: Vec<(String, String)> = std::env::vars().collect();
    for (key, value) in &base.env {
        env.retain(|(known, _)| known != key);
        env.push((key.clone(), value.clone()));
    }
    let run = |args: Vec<String>| {
        let binary = base.binary.clone();
        let env = env.clone();
        let prompt = request.prompt.clone();
        let directory = directory.to_path_buf();
        async move { run_cli(&binary, &args, &directory, &env, &prompt, CLI_TIMEOUT).await }
    };
    let spawn_failed =
        |error: std::io::Error| spawn_error("claude", &error, "Failed to spawn Claude CLI process");
    let mut result = run(args(true)).await.map_err(spawn_failed)?;
    if let Some((_, stderr, code)) = &result
        && *code != 0
        && stderr.contains(&format!("error: unknown option '{NO_SESSION_PERSISTENCE}'"))
    {
        result = run(args(false)).await.map_err(spawn_failed)?;
    }
    let (stdout, stderr, code) =
        result.ok_or_else(|| "Claude CLI request timed out.".to_owned())?;
    if code != 0 {
        let detail = claude_error_result(stdout.trim()).unwrap_or_else(|| {
            if stderr.trim().is_empty() {
                stdout.trim().to_owned()
            } else {
                stderr.trim().to_owned()
            }
        });
        return Err(if detail.is_empty() {
            format!("Claude CLI command failed with code {code}.")
        } else {
            format!("Claude CLI command failed: {detail}")
        });
    }
    let output: Value = serde_json::from_str(&stdout)
        .map_err(|_| "Claude CLI returned unexpected output format.".to_owned())?;
    let envelope = match &output {
        Value::Object(object) if object.contains_key("structured_output") => Some(output.clone()),
        Value::Array(messages) => messages
            .iter()
            .rev()
            .find(|m| m["type"] == "result")
            .cloned(),
        _ => return Err("Claude CLI returned unexpected output format.".into()),
    };
    envelope
        .map(|envelope| envelope["structured_output"].clone())
        .filter(request.accepts)
        .ok_or_else(|| "Claude returned invalid structured output.".to_owned())
}

/// The generator's name for messages: its label, else the host it reaches.
fn generator_label(config: &Value) -> String {
    if let Some(label) = str_field(config, "label").filter(|label| !label.is_empty()) {
        return label.to_owned();
    }
    url::Url::parse(str_field(config, "baseUrl").unwrap_or_default())
        .ok()
        .and_then(|url| {
            url.host_str().map(|host| match url.port() {
                Some(port) => format!("{host}:{port}"),
                None => host.to_owned(),
            })
        })
        .unwrap_or_else(|| "The model API".to_owned())
}

fn endpoint(config: &Value, path: &str) -> Option<String> {
    let mut url = url::Url::parse(str_field(config, "baseUrl")?).ok()?;
    url.set_query(None);
    url.set_fragment(None);
    let base = url.path().trim_end_matches('/').to_owned();
    url.set_path(&format!("{base}{path}"));
    Some(url.to_string())
}

fn describe_status(label: &str, status: u16, message: Option<&str>) -> String {
    let reason = match status {
        401 | 403 => "rejected the API key".to_owned(),
        404 => "couldn't find that model or endpoint".to_owned(),
        429 => "is rate-limiting requests".to_owned(),
        other => format!("returned HTTP {other}"),
    };
    let detail: Option<String> = message
        .map(|message| message.trim().chars().take(300).collect::<String>())
        .filter(|detail| !detail.is_empty());
    match detail {
        Some(detail) => format!("{label} {reason}: {detail}"),
        None => format!("{label} {reason}."),
    }
}

/// A model API from settings `textGenerators` (`TextGenerators.runner`).
async fn generate_with_api(config: &Value, request: &TextRequest) -> Result<Value, GenError> {
    let label = generator_label(config);
    if config["enabled"] == json!(false) {
        return Err(format!("{label} is off. Turn it on in Settings → Providers.").into());
    }
    let text = api_text(config, request, &label)
        .await
        .map_err(|detail| GenError {
            detail,
            cause: Some(json!({"message": "", "name": "TextGeneratorRequestError"})),
        })?;
    let invalid = |message: String| GenError {
        detail: format!("{label} returned invalid structured output."),
        cause: Some(json!({"message": message, "name": "SchemaError"})),
    };
    let value = serde_json::from_str::<Value>(&extract_json_object(&text))
        .map_err(|_| invalid("Expected a valid JSON string".into()))?;
    if (request.accepts)(&value) {
        return Ok(value);
    }
    Err(invalid(schema_issue(&request.schema, &value)))
}

/// Effect Schema's message for the first problem decoding `value` with a struct of required
/// fields: `Expected object`, `Missing key` or the field's expected type, with its path.
fn schema_issue(schema: &str, value: &Value) -> String {
    let Some(object) = value.as_object() else {
        return "Expected object".into();
    };
    let schema: Value = serde_json::from_str(schema).unwrap_or(Value::Null);
    for key in schema["required"].as_array().into_iter().flatten() {
        let Some(key) = key.as_str() else { continue };
        let at = serde_json::to_string(key).unwrap_or_default();
        let expected = schema["properties"][key]["type"]
            .as_str()
            .unwrap_or("string");
        match object.get(key) {
            None => return format!("Missing key\n  at [{at}]"),
            Some(field) => {
                let matches = match expected {
                    "string" => field.is_string(),
                    "boolean" => field.is_boolean(),
                    "number" => field.is_number(),
                    _ => true,
                };
                if !matches {
                    return format!("Expected {expected}\n  at [{at}]");
                }
            }
        }
    }
    "Invalid data".into()
}

/// The request to a model API, up to its reply text; `Err` is a `TextGeneratorRequestError`.
async fn api_text(config: &Value, request: &TextRequest, label: &str) -> Result<String, String> {
    let label = label.to_owned();
    let api_key = match &config["apiKey"] {
        Value::String(key) => key.clone(),
        Value::Null => String::new(),
        _ => {
            return Err(format!(
                "{label}'s API key is kept in a secret provider this server cannot read yet."
            ));
        }
    };
    let model = str_field(&request.selection, "model").unwrap_or_default();
    let anthropic = str_field(config, "kind") == Some("anthropic");
    let unreachable = || format!("Couldn't reach {label}. Check the base URL and your connection.");
    let url = endpoint(
        config,
        if anthropic {
            "/messages"
        } else {
            "/chat/completions"
        },
    )
    .ok_or_else(unreachable)?;
    let client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|_| unreachable())?;
    let messages = json!([{"role": "user", "content": request.prompt}]);
    let mut builder = client.post(url);
    builder = if anthropic {
        builder
            .header("x-api-key", &api_key)
            .header("anthropic-version", "2023-06-01")
            .json(&json!({"model": model, "max_tokens": 8192, "messages": messages}))
    } else {
        let builder = builder.json(&json!({"model": model, "messages": messages}));
        if api_key.is_empty() {
            builder
        } else {
            builder.bearer_auth(&api_key)
        }
    };
    let send = async {
        let response = builder.send().await.map_err(|_| unreachable())?;
        let status = response.status().as_u16();
        let body: Option<Value> = response.json().await.ok();
        Ok::<_, String>((status, body))
    };
    let (status, body) = tokio::time::timeout(GENERATE_TIMEOUT, send)
        .await
        .map_err(|_| format!("{label} took too long to respond."))??;
    if !(200..300).contains(&status) {
        let message = body
            .as_ref()
            .and_then(|body| body["error"]["message"].as_str());
        return Err(describe_status(&label, status, message));
    }
    let unreadable = || format!("{label} returned a reply T3 Code couldn't read.");
    let body = body.ok_or_else(unreadable)?;
    let text = if anthropic {
        if body["stop_reason"] == "max_tokens" {
            return Err(format!("{label} reached its output limit."));
        }
        body["content"]
            .as_array()
            .ok_or_else(unreadable)?
            .iter()
            .filter(|block| block["type"] == "text")
            .filter_map(|block| block["text"].as_str())
            .collect::<String>()
            .trim()
            .to_owned()
    } else {
        let choice = body["choices"].as_array().ok_or_else(unreadable)?.first();
        if choice.is_some_and(|choice| choice["finish_reason"] == "length") {
            return Err(format!("{label} reached its output limit."));
        }
        choice
            .and_then(|choice| choice["message"]["content"].as_str())
            .unwrap_or_default()
            .trim()
            .to_owned()
    };
    if text.is_empty() {
        return Err(format!("{label} returned no text."));
    }
    Ok(text)
}

/// `extractJsonObject`: the first balanced `{...}` that parses, else the first balanced one.
fn extract_json_object(raw: &str) -> String {
    let trimmed = raw.trim();
    let bytes = trimmed.as_bytes();
    let mut first_object: Option<&str> = None;
    for (start, _) in trimmed.match_indices('{') {
        let mut depth = 0usize;
        let mut in_string = false;
        let mut escaped = false;
        let mut end = None;
        for (offset, &byte) in bytes[start..].iter().enumerate() {
            if in_string {
                match (escaped, byte) {
                    (true, _) => escaped = false,
                    (false, b'\\') => escaped = true,
                    (false, b'"') => in_string = false,
                    _ => {}
                }
                continue;
            }
            match byte {
                b'"' => in_string = true,
                b'{' => depth += 1,
                b'}' => {
                    depth -= 1;
                    if depth == 0 {
                        end = Some(start + offset);
                        break;
                    }
                }
                _ => {}
            }
        }
        let Some(end) = end else { continue };
        let candidate = &trimmed[start..=end];
        if serde_json::from_str::<Value>(candidate).is_ok() {
            return candidate.to_owned();
        }
        first_object.get_or_insert(candidate);
    }
    match (first_object, trimmed.find('{')) {
        (Some(object), _) => object.to_owned(),
        (None, Some(start)) => trimmed[start..].to_owned(),
        (None, None) => trimmed.to_owned(),
    }
}
