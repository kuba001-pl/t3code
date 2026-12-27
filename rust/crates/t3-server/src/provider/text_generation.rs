//! Text generation for thread titles (`TextGeneration.generateThreadTitle`): a model API from
//! settings `textGenerators`, else the selected provider instance's CLI (`codex exec`,
//! `claude -p`), falling back to another installed instance when the selection cannot run.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{LazyLock, Mutex};
use std::time::Duration;

use serde_json::{Map, Value, json};
use tokio::io::AsyncWriteExt;

use super::{Providers, attachments, claude_catalog, codex_launch, lock};
use crate::orchestration::str_field;
use crate::orchestration::title_prompt::{self, OUTPUT_SCHEMA};
use crate::server_config::read_settings;

const CLI_TIMEOUT: Duration = Duration::from_secs(180);
/// `INVESTIGATION_TIMEOUT_MS`.
const INVESTIGATION_TIMEOUT: Duration = Duration::from_secs(15 * 60);
/// `--tools` takes bare names; patterns go in the allow list.
const CLAUDE_INVESTIGATION_TOOLS: &str = "Read,Grep,Glob,Bash";
/// In dontAsk mode every call outside this list, Bash included, is refused.
const CLAUDE_INVESTIGATION_ALLOWED: &str =
    "Read,Grep,Glob,Bash(git diff:*),Bash(git log:*),Bash(git show:*)";
/// Denies override allows: a trailing `--output` or `-o` could otherwise write anywhere.
const CLAUDE_INVESTIGATION_DENIED: &str = "Bash(git * --output*),Bash(git * -o *)";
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
    /// The message's attachments; its images are shown to a model that takes them.
    pub attachments: Vec<Value>,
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
    /// The message's attachments; its images are shown to a model that takes them.
    pub attachments: Vec<Value>,
    /// The agent reads `cwd`, a checkout of the content under review, with read-only tools; paths
    /// the user configured resolve in this project folder instead (`investigate.projectCwd`).
    pub investigates_for: Option<PathBuf>,
}

impl TextRequest {
    fn timeout(&self) -> Duration {
        match self.investigates_for {
            Some(_) => INVESTIGATION_TIMEOUT,
            None => CLI_TIMEOUT,
        }
    }

    pub(super) fn images(&self) -> impl Iterator<Item = &Value> {
        self.attachments
            .iter()
            .filter(|attachment| attachment["type"] == "image")
    }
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
        "fx" | "kiro" | "pi" | "muse" | "acpRegistry" => "default",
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
                attachments: request.attachments,
                investigates_for: None,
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
        let investigates = request.investigates_for.is_some();
        // A model API needs no provider snapshot, so it does not wait for the first probe.
        let settings = read_settings(&config.settings_path());
        let generator = settings
            .get("textGenerators")
            .and_then(|generators| generators.get(&instance));
        if let Some(generator) = generator.filter(|_| !investigates) {
            return generate_with_api(generator, &request).await;
        }
        let is_generator = generator.is_some();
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
        let reads_checkouts = |provider: &Value| {
            matches!(str_field(provider, "driver"), Some("codex" | "claudeAgent"))
        };
        // A review guide reaches a model API or an agent that cannot read a checkout only to fall
        // back from it.
        let cannot_investigate =
            investigates && (is_generator || selected.is_some_and(|p| !reads_checkouts(p)));
        let now = crate::time::now_ms();
        let unusable = cannot_investigate
            || selected_disabled
            || selected.is_some_and(|p| exhausted_window(p, now, model))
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
                            && (!investigates || reads_checkouts(p))
                            && !exhausted_window(p, now, model)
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
            let default = settings
                .get("defaultModelSelection")
                .unwrap_or(&Value::Null);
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
                    let differs = |candidate: &str| {
                        if same_instance {
                            candidate != model
                        } else {
                            *id != instance
                        }
                    };
                    // A custom model that is the threads' default comes first on its instance.
                    let default_model = str_field(default, "model").unwrap_or_default();
                    let is_custom = str_field(default, "instanceId") == Some(id)
                        && configured.is_some_and(|instance| {
                            super::status_cursor::custom_model_entries(&instance["config"])
                                .iter()
                                .any(|entry| entry.slug == default_model)
                        });
                    if is_custom && differs(default_model) && usable(id, default_model) {
                        return Some(default.clone());
                    }
                    let driver_model = default_text_model(driver);
                    (differs(driver_model) && usable(id, driver_model))
                        .then(|| json!({"instanceId": id, "model": driver_model}))
                })
            };
            if let Some(fallback) = pick(false).or_else(|| pick(true)) {
                selection = fallback;
            }
        }
        let chosen = str_field(&selection, "instanceId")
            .unwrap_or_default()
            .to_owned();
        if cannot_investigate && chosen == instance {
            return Err(GenError::from("Review guides need a coding agent that can read the checkout. None is ready. Pick Codex or Claude as the review guide model in Settings → Source control & issues.".to_owned()));
        }
        if selected_disabled && chosen == instance {
            return Err(GenError::from("No text generation provider is available. Enable a provider that can generate text in Settings → Providers.".to_owned()));
        }
        let driver = crate::orchestration::commands::instance_driver(&settings, &chosen);
        let entry = super::instance_entry(&self.engine.config, &chosen);
        let _installed = self.installations.hold(&chosen).await;
        match driver.as_str() {
            "codex" => {
                let snapshot = super::status::cached_snapshot(&config.caches_dir(), &chosen);
                let images = request
                    .images()
                    .filter_map(|image| attachments::resolve_path(&config.attachments_dir(), image))
                    .filter(|path| path.is_file())
                    .collect();
                let run = async |instance: &Value| {
                    let (snapshot, custom) = (snapshot.as_ref(), &entry["config"]);
                    run_codex(instance, custom, snapshot, &selection, &request, images).await
                };
                let generated = if super::codex_managed::is_managed(&entry) {
                    let managed = &self.status.managed;
                    let done = managed.run(&chosen, &entry, run).await;
                    done.unwrap_or_else(|refused| Err(refused.detail()))
                } else {
                    run(&entry).await
                };
                generated.map_err(GenError::from)
            }
            "claudeAgent" => {
                // One fixed folder for titles: Claude Code keeps a projects entry per cwd.
                let directory = if request.operation == "generateThreadTitle" {
                    config.caches_dir().join("claude-title")
                } else {
                    PathBuf::from(&request.cwd)
                };
                let attachments = config.attachments_dir();
                std::fs::create_dir_all(&directory)
                    .map_err(|_| "Failed to create title directory".to_owned())?;
                let scope = super::claude_routes::scope(&chosen, &entry, &directory, None).await;
                run_claude(
                    &entry,
                    &scope,
                    &directory,
                    &selection,
                    &request,
                    &attachments,
                )
                .await
                .map_err(GenError::from)
            }
            "opencode" => {
                let attachments = config.attachments_dir();
                let launch =
                    super::status_opencode::launch_of(&entry, &super::opencode::host_cwd());
                let text = super::opencode_text::generate(
                    &chosen,
                    &launch,
                    &selection,
                    &request,
                    &attachments,
                )
                .await?;
                decode_reply(&request, "OpenCode", &text)
            }
            "antigravity" => {
                let instance = self
                    .status
                    .antigravity(&chosen)
                    .ok_or_else(|| "Antigravity text generation failed.".to_owned())?;
                let text = instance.generate_text(&selection, &request.prompt).await?;
                decode_reply(&request, "Antigravity", &text)
            }
            "cursor" => super::agent_text::cursor(self, &chosen, &entry, &selection, &request)
                .await
                .map_err(GenError::from),
            "pi" => {
                let text = super::agent_text::pi(&entry, &selection, &request).await?;
                decode_reply(&request, "Pi", &text)
            }
            "muse" => {
                let snapshot = super::status::cached_snapshot(&config.caches_dir(), &chosen);
                let models = snapshot.as_ref().and_then(|s| s["models"].as_array());
                let models = models.map(Vec::as_slice).unwrap_or_default();
                let text = super::agent_text::muse(&entry, models, &selection, &request).await?;
                decode_reply(&request, "Muse", &text)
            }
            "acpRegistry" => {
                let launchable = super::acp_registry_install::launchable(
                    &config.base_dir,
                    &config.caches_dir(),
                    &entry,
                )
                .await;
                let entry =
                    launchable.map_err(|_| "The ACP text generation request failed.".to_owned())?;
                let text =
                    super::agent_text::acp(&chosen, &entry, &selection, &request.prompt).await?;
                decode_reply(&request, "ACP agent", &text)
            }
            other => Err(GenError::from(format!(
                "Text generation with {other} is not supported by this server yet."
            ))),
        }
    }
}

/// `decodeJsonReply`.
pub(super) fn decode_reply(
    request: &TextRequest,
    provider: &str,
    text: &str,
) -> Result<Value, GenError> {
    serde_json::from_str::<Value>(&extract_json_object(text))
        .ok()
        .filter(request.accepts)
        .ok_or_else(|| format!("{provider} returned invalid structured output.").into())
}

/// A one-shot CLI run: stdout, stderr and the exit code, or the spawn failure.
async fn run_cli(
    binary: &str,
    args: &[String],
    cwd: &Path,
    env: &[(String, String)],
    unset: &[&str],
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
    for name in unset {
        command.env_remove(name);
    }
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
    configured: &Value,
    snapshot: Option<&Value>,
    selection: &Value,
    request: &TextRequest,
    images: Vec<PathBuf>,
) -> Result<Value, String> {
    let config = &instance["config"];
    let binary = str_field(config, "binaryPath")
        .filter(|path| !path.is_empty())
        .unwrap_or("codex")
        .to_owned();
    let unset = codex_launch::env_remove(instance);
    let mut env = vec![(
        "CODEX_INTERNAL_ORIGINATOR_OVERRIDE".to_owned(),
        "T3 Code".to_owned(),
    )];
    for (key, value) in std::env::vars() {
        env.retain(|(known, _)| *known != key);
        env.push((key, value));
    }
    env.extend(super::acp_flavor::instance_env(instance));
    if !super::codex_managed::is_managed(instance) {
        super::vendor_path::append(&mut env);
    }
    env.retain(|(name, _)| !unset.contains(&name.as_str()));
    if let Some(home) = super::codex_home::Layout::of(instance).effective {
        env.push(("CODEX_HOME".into(), home.display().to_string()));
    }
    let cwd = PathBuf::from(&request.cwd);
    let list_failed =
        || "Codex could not list its MCP servers to turn them off for this request.".to_owned();
    let launch_args = codex_launch::configured_args(instance);
    let mut list_args = codex_launch::mcp_list_args(&launch_args);
    list_args.extend(CODEX_NO_PLUGIN_ARGS.iter().map(|a| (*a).to_owned()));
    list_args.extend(["mcp", "list", "--json"].map(str::to_owned));
    let listed = run_cli(
        &binary,
        &list_args,
        &cwd,
        &env,
        &unset,
        "",
        MCP_LIST_TIMEOUT,
    )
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
    // A model the user added is sent as asked even when the status does not list it.
    let custom = super::status_cursor::custom_model_entries(configured);
    let known = models
        .iter()
        .any(|m| str_field(m, "slug") == Some(requested))
        || custom.iter().any(|entry| entry.slug == requested);
    let family = super::model_manifest::codex_family(requested);
    let matched = known.then_some(requested).or_else(|| {
        let mut slugs = listed_models.iter().filter_map(|m| str_field(m, "slug"));
        slugs.find(|slug| super::model_manifest::codex_family(slug) == family)
    });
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
            .filter(|tier| *tier != "default" && !super::codex_managed::is_managed(instance))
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
    ]);
    for image in images {
        args.extend(["--image".to_owned(), image.display().to_string()]);
    }
    args.push("-".to_owned());
    let (stdout, stderr, code) = run_cli(
        &binary,
        &args,
        &cwd,
        &env,
        &unset,
        &request.prompt,
        request.timeout(),
    )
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
    scope: &claude_catalog::Scope,
    directory: &Path,
    selection: &Value,
    request: &TextRequest,
    attachments_dir: &Path,
) -> Result<Value, String> {
    /// Models that refused images as such, which are not sent any again.
    static TEXT_ONLY: Mutex<BTreeSet<String>> = Mutex::new(BTreeSet::new());
    static IMAGES_UNSUPPORTED: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(
            r"(?i)image[^\n]*(?:not support|unsupported)|(?:not support|unsupported)[^\n]*image",
        )
        .expect("a valid built-in pattern")
    });
    let base = super::claude::launch_base(instance);
    let options = &selection["options"];
    let picked = str_field(selection, "model").unwrap_or_default();
    let listed = scope.model_slug(picked);
    let model = scope.api_model(listed.as_deref().unwrap_or(picked), options);
    let effort = scope.effort(picked, options);
    let project = request.investigates_for.as_deref();
    let own_settings = base
        .launch_args
        .settings(project.unwrap_or_else(|| Path::new(&request.cwd)))?;
    let mut settings = match project {
        Some(_) => investigation_settings(claude_user_settings(&base.env), own_settings),
        None => own_settings.unwrap_or_default(),
    };
    settings.insert("disableAllHooks".into(), json!(true));
    if listed.is_some() {
        let picks = scope.selection_settings(picked, options);
        settings.extend(
            picks
                .into_iter()
                .filter(|(name, value)| name != "fastMode" || *value == true),
        );
    }
    let mut settings = Value::Object(settings).to_string();
    // The user's settings can hold credentials; a file keeps them out of the process list.
    let mut _settings_file = None;
    if project.is_some() {
        let failed = |_| "Failed to write Claude CLI settings".to_owned();
        let file = tempfile::Builder::new()
            .prefix("t3code-claude-settings-")
            .suffix(".json")
            .tempfile()
            .map_err(failed)?;
        std::fs::write(file.path(), &settings).map_err(failed)?;
        settings = file.path().display().to_string();
        _settings_file = Some(file);
    }
    let images = if lock(&TEXT_ONLY).contains(&model) {
        Vec::new()
    } else {
        claude_images(request, attachments_dir)
    };
    let timed_out = || "Claude CLI request timed out.".to_owned();
    let managed = Path::new("/etc/claude-code/managed-mcp.json").exists();
    // `claude -p` takes images only in a stream-json message.
    let args = |persistence: bool, with_images: bool| {
        let format: &[&str] = if with_images {
            &[
                "--input-format",
                "stream-json",
                "--output-format",
                "stream-json",
                "--verbose",
            ]
        } else {
            &["--output-format", "json"]
        };
        let mut args = vec!["-p".to_owned()];
        args.extend(format.iter().map(|arg| (*arg).to_owned()));
        args.extend(["--json-schema", &request.schema, "--model", &model].map(str::to_owned));
        if let Some(effort) = &effort {
            args.extend(["--effort".to_owned(), effort.clone()]);
        }
        args.extend(["--settings".to_owned(), settings.clone()]);
        args.extend(
            match project {
                Some(_) => vec![
                    "--tools",
                    CLAUDE_INVESTIGATION_TOOLS,
                    "--allowedTools",
                    CLAUDE_INVESTIGATION_ALLOWED,
                    "--disallowedTools",
                    CLAUDE_INVESTIGATION_DENIED,
                    "--setting-sources",
                    "",
                ],
                None => vec!["--tools", ""],
            }
            .into_iter()
            .map(str::to_owned),
        );
        args.push("--disable-slash-commands".to_owned());
        if persistence {
            args.push(NO_SESSION_PERSISTENCE.to_owned());
        }
        if !managed {
            args.push("--strict-mcp-config".to_owned());
        }
        args.extend(["--permission-mode", "dontAsk"].map(str::to_owned));
        args
    };
    let attempt = async |with_images: bool| {
        let stdin = if with_images {
            let mut content = vec![json!({"type": "text", "text": request.prompt})];
            content.extend(images.iter().cloned());
            let message = json!({"type": "user", "message": {"role": "user", "content": content}});
            format!("{message}\n")
        } else {
            request.prompt.clone()
        };
        let run = async |persistence: bool| {
            run_cli(
                &base.binary,
                &args(persistence, with_images),
                directory,
                &base.env,
                super::claude::HOST_SESSION_VARIABLES,
                &stdin,
                request.timeout(),
            )
            .await
            .map_err(|error| spawn_error("claude", &error, "Failed to spawn Claude CLI process"))?
            .ok_or_else(timed_out)
        };
        let mut result = run(true).await?;
        if result.2 != 0
            && result
                .1
                .contains(&format!("error: unknown option '{NO_SESSION_PERSISTENCE}'"))
        {
            result = run(false).await?;
        }
        if with_images {
            // One message per line, the result last.
            result.0 = result
                .0
                .trim()
                .lines()
                .next_back()
                .unwrap_or_default()
                .to_owned();
        }
        Ok::<_, String>(result)
    };
    let work = async {
        let with_images = attempt(!images.is_empty()).await?;
        if with_images.2 == 0 || images.is_empty() {
            return Ok(with_images);
        }
        let without = attempt(false).await?;
        let refusal = format!("{}\n{}", with_images.0, with_images.1);
        if without.2 == 0 && IMAGES_UNSUPPORTED.is_match(&refusal) {
            lock(&TEXT_ONLY).insert(model.clone());
        }
        Ok(without)
    };
    let (stdout, stderr, code) = tokio::time::timeout(request.timeout(), work)
        .await
        .unwrap_or_else(|_| Err(timed_out()))?;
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

/// `readClaudeUserSettings`.
fn claude_user_settings(env: &[(String, String)]) -> Option<Map<String, Value>> {
    let path = super::claude_fork::config_dir(env)?.join("settings.json");
    match serde_json::from_str(&std::fs::read_to_string(path).ok()?) {
        Ok(Value::Object(settings)) => Some(settings),
        _ => None,
    }
}

/// `investigationSettings`: both sources merged as Claude Code would, keeping of `permissions`
/// only the deny rules. Allow rules, extra folders and a default mode would approve calls beyond
/// the investigation's own list.
fn investigation_settings(
    user: Option<Map<String, Value>>,
    launch_args: Option<Map<String, Value>>,
) -> Map<String, Value> {
    let mut deny: Vec<Value> = Vec::new();
    let rules = [&user, &launch_args].into_iter().flatten();
    let rules = rules.filter_map(|source| source.get("permissions")?["deny"].as_array());
    for rule in rules.flatten() {
        if !deny.contains(rule) {
            deny.push(rule.clone());
        }
    }
    let mut settings = user.unwrap_or_default();
    merge_settings(&mut settings, launch_args.unwrap_or_default());
    settings.shift_remove("permissions");
    if !deny.is_empty() {
        settings.insert("permissions".into(), json!({"deny": deny}));
    }
    settings
}

/// `deepMerge`.
fn merge_settings(current: &mut Map<String, Value>, patch: Map<String, Value>) {
    for (key, value) in patch {
        match (current.get_mut(&key), value) {
            (Some(Value::Object(existing)), Value::Object(value)) => {
                merge_settings(existing, value);
            }
            (_, value) => {
                current.insert(key, value);
            }
        }
    }
}

/// `exhaustedUsageWindow` for a model: the account has nothing left that this model may use.
fn exhausted_window(provider: &Value, now: i64, model: &str) -> bool {
    let windows = provider["usageLimits"]["windows"].as_array();
    let windows = windows.map(Vec::as_slice).unwrap_or_default();
    let lists = |list: &Value, id: &str| {
        (list.as_array()).is_none_or(|ids| ids.iter().any(|listed| listed == id))
    };
    let family = model.split('/').next().unwrap_or_default();
    let resets_later = |window: &Value| {
        let resets_at = str_field(window, "resetsAt").and_then(crate::time::parse_iso);
        resets_at.is_none_or(|at| at > now)
    };
    let mut ids = windows
        .iter()
        .filter(|window| {
            window["usedPercent"].as_f64().unwrap_or(0.0) >= 100.0
                && lists(&window["modelIds"], model)
                && lists(&window["providerIds"], family)
                && resets_later(window)
        })
        .map(|window| str_field(window, "id").unwrap_or_default());
    match str_field(provider, "driver") {
        Some("cursor") => {
            let ids: Vec<&str> = ids.collect();
            let is_auto = ["auto", "default", "grok", "composer"]
                .iter()
                .any(|prefix| model.starts_with(prefix));
            ids.contains(&"apiPercentUsed") && (!is_auto || ids.contains(&"autoPercentUsed"))
        }
        Some("antigravity") => {
            // Gemini and Claude/GPT ("3p-") models are metered in separate buckets. A saved
            // default is an alias of the model the instance advertises.
            let models = provider["models"].as_array().into_iter().flatten();
            let slug = models
                .filter(|entry| {
                    let mut aliases = entry["aliases"].as_array().into_iter().flatten();
                    aliases.any(|alias| alias == model)
                })
                .find_map(|entry| str_field(entry, "slug"))
                .unwrap_or(model);
            let is_known = ["gemini-", "claude-", "gpt-"]
                .iter()
                .any(|family| slug.starts_with(family));
            ids.any(|id| {
                let is_gemini = id.starts_with("gemini-");
                !(is_gemini || id.starts_with("3p-"))
                    || !is_known
                    || is_gemini == slug.starts_with("gemini-")
            })
        }
        // Seat-based plans spend credits only past their plan windows, so the credit cap blocks
        // only plans without them.
        Some("codex") => {
            let has_plan = windows
                .iter()
                .any(|window| window["id"] == "primary" || window["id"] == "secondary");
            ids.any(|id| id != "individual" || !has_plan)
        }
        Some("opencode") => {
            ids.any(|id| !id.starts_with("go_") || model.starts_with("opencode-go/"))
        }
        _ => ids.next().is_some(),
    }
}

/// The message's images as content blocks (`readImageBlocks`).
fn claude_images(request: &TextRequest, dir: &Path) -> Vec<Value> {
    let block = |image: &Value| {
        let image = attachments::read_image(dir, image).ok()?;
        Some(json!({"type": "image", "source":
            {"type": "base64", "media_type": image.mime_type, "data": image.data}}))
    };
    request.images().filter_map(block).collect()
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
    let client = crate::http_client::builder()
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
