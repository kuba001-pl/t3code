//! Claude sessions over the Claude Code CLI in stream-json mode, driven the way the Claude Agent
//! SDK drives it for the TS adapter (`makeClaudeQueryOptions` → the SDK's argv, `initialize`
//! control request, user messages on stdin, `can_use_tool` / `hook_callback` answers,
//! `interrupt`, `set_model`). One CLI process per thread, resumed by session id after it exits.
//! The CLI is the user's own install and login; this server never reads its credentials.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{Map, Value, json};
use tokio::sync::mpsc;

use super::claude_adapter::{self, ClaudeContext, ClaudeTurn, Pending};
use super::claude_catalog::Scope;
use super::claude_history;
use super::claude_launch::{self, LaunchArgs};
use super::claude_tasks;
use super::claude_tools;
use super::instructions;
use super::mcp::McpLease;
use super::stream_json::StreamJsonClient;
use super::{
    ProviderError, Providers, RunStartContext, Started, Writer, begin_run, canonical_session,
    checkpoint_effects, failed, finalize, instance_entry, lock, run_settled, session_events,
};
use crate::host::local_servers::has_agent_server_for_threads;
use crate::mcp::sessions::McpProviderSessionConfig;
use crate::orchestration::{ids, str_field};
use crate::server_config::read_settings;
use crate::workspace::thread_folders::ThreadWorkspace;

/// `ClaudeProviderCapabilitiesV2`, reduced to what this port implements: no fork, rollback,
/// steering, background work or subagent handling yet.
pub fn capabilities() -> Value {
    json!({
        "sessions": {"supportsMultipleProviderThreadsPerSession": false, "supportsModelSwitchInSession": true,
            "supportsProviderSwitchingViaHandoff": true, "supportsRuntimeModeSwitchInSession": false,
            "pendingRequestsSurviveRestart": false},
        "threads": {"canCreateEmptyThread": true, "canReadThreadSnapshot": false, "canRollbackThread": true,
            "canForkThread": true, "canForkFromTurn": true, "canForkWhileSourceRunning": true,
            "canForkFromSubagentThread": false, "exposesNativeThreadId": true},
        "turns": {"exposesNativeTurnId": false, "emitsTurnStarted": true, "emitsTurnCompleted": true,
            "supportsInterrupt": true, "supportsNativeResume": true, "supportsActiveSteering": true,
            "activeSteeringInterruptsTools": false, "activeSteeringDuringCompaction": true,
            "supportsSteeringByInterruptRestart": false, "supportsQueuedMessages": true,
            "terminalStatusQuality": "strong"},
        "streaming": {"streamsAssistantText": true, "streamsReasoning": true, "streamsToolOutput": false,
            "streamsPlanText": false, "emitsMessageCompleted": true},
        "tools": {"exposesToolItemIds": true, "emitsToolStarted": true, "emitsToolCompleted": true,
            "emitsToolOutput": true, "supportsMcpTools": true, "supportsDynamicToolCallbacks": true,
            "supportsBackgroundWait": true},
        "approvals": {"supportsCommandApproval": true, "supportsFileReadApproval": true,
            "supportsFileChangeApproval": true, "supportsApplyPatchApproval": false,
            "approvalsHaveNativeRequestIds": true, "approvalCallbacksAreLiveOnly": true,
            "approvalsCanOriginateFromSubagents": false},
        "planning": {"emitsPlanUpdated": true, "emitsTodoList": true, "emitsProposedPlan": true,
            "supportsStructuredQuestions": true, "planDeltasHaveItemIds": false},
        "subagents": {"supportsSubagents": true, "exposesSubagentThreadIds": false,
            "emitsSubagentLifecycle": true, "canWaitForSubagents": false, "canCloseSubagents": false,
            "canForkSubagentThread": false},
        "context": {"acceptsSystemContext": true, "acceptsDeveloperContext": true,
            "acceptsSyntheticUserContext": true, "canGenerateSummaries": true,
            "canConsumeHandoffSummaries": true, "supportsDeltaHandoff": true,
            "supportsFullThreadHandoff": true, "maxRecommendedHandoffChars": null},
        "checkpointing": {"appCanCheckpointFilesystem": true, "supportsNestedCheckpointScopes": true,
            "providerCanRollbackConversation": true, "providerRollbackReturnsSnapshot": true,
            "providerCanReadConversationSnapshot": false},
        "identity": {"nativeThreadIds": "strong", "nativeTurnIds": "weak", "nativeItemIds": "strong",
            "nativeRequestIds": "strong"},
        "runtimePolicy": {"enforcement": "native"},
    })
}

/// The binary and environment of a Claude instance (`ClaudeSettings.binaryPath`, `homePath`).
pub struct Launch {
    pub binary: String,
    pub env: Vec<(String, String)>,
    pub launch_args: LaunchArgs,
    /// `ClaudeSettings.autoCompactWindow`, empty when unset.
    auto_compact_window: String,
}

/// A Claude Code session that launched T3 exports these; a claude started with them acts as part of
/// that session.
pub(super) const HOST_SESSION_VARIABLES: &[&str] = &[
    "CLAUDECODE",
    "CLAUDE_CODE_SESSION_ID",
    "CLAUDE_CODE_HOST_SESSION_ID",
    "CLAUDE_CODE_CHILD_SESSION",
    "CLAUDE_CODE_SESSION_ATTENDED",
    "CLAUDE_CODE_MESSAGING_SOCKET",
    "CLAUDE_CODE_MESSAGING_TOKEN",
    "CLAUDE_CODE_EXECPATH",
    "CLAUDE_CODE_DESKTOP_APP_VERSION",
    "CLAUDE_EFFORT",
    "CLAUDE_PID",
    "CLAUDE_AGENT_SDK_VERSION",
];

pub fn launch_base(instance: &Value) -> Launch {
    let config = &instance["config"];
    let binary = str_field(config, "binaryPath")
        .filter(|path| !path.trim().is_empty())
        .unwrap_or("claude")
        .to_owned();
    let mut env = vec![("CLAUDE_CODE_ENTRYPOINT".to_owned(), "t3-code".to_owned())];
    env.extend(super::acp_flavor::instance_env(instance));
    super::vendor_path::append(&mut env);
    if let Some(home) = str_field(config, "homePath").filter(|path| !path.trim().is_empty()) {
        env.push((
            "CLAUDE_CONFIG_DIR".to_owned(),
            super::codex::expand_home(home),
        ));
    }
    // Claude Code reads its entrypoint from the process env, not its settings `env`, so a
    // settings override is applied here (`mergeClaudeProcessEnvironment`).
    if config["enabled"] != false
        && instance["enabled"] != false
        && let Some(entrypoint) = settings_entrypoint(&env)
    {
        env.push(("CLAUDE_CODE_ENTRYPOINT".to_owned(), entrypoint));
    }
    Launch {
        binary,
        env,
        launch_args: LaunchArgs::parse(str_field(config, "launchArgs").unwrap_or_default()),
        auto_compact_window: str_field(config, "autoCompactWindow")
            .unwrap_or_default()
            .trim()
            .to_owned(),
    }
}

/// `readClaudeSettingsEnv(...).CLAUDE_CODE_ENTRYPOINT`: the user settings, then managed
/// settings, the later file winning.
fn settings_entrypoint(env: &[(String, String)]) -> Option<String> {
    let config_dir = super::claude_fork::config_dir(env)?;
    let mut entrypoint = None;
    for path in [
        config_dir.join("settings.json"),
        super::claude_modes::managed_settings(),
    ] {
        let Some(settings) = std::fs::read_to_string(&path)
            .ok()
            .and_then(|text| serde_json::from_str::<Value>(&text).ok())
        else {
            continue;
        };
        if let Some(value) = settings["env"]["CLAUDE_CODE_ENTRYPOINT"].as_str() {
            entrypoint = Some(value.to_owned());
        }
    }
    entrypoint.filter(|value| !value.is_empty())
}

/// The SDK's fixed transport flags.
pub fn stream_json_args() -> Vec<String> {
    [
        "--output-format",
        "stream-json",
        "--verbose",
        "--input-format",
        "stream-json",
    ]
    .iter()
    .map(|arg| (*arg).to_owned())
    .collect()
}

/// `permissionModeForClaudeRuntimePolicy` without an explicit approval or sandbox policy.
pub fn permission_mode(runtime_mode: &str, interaction_mode: &str) -> &'static str {
    if interaction_mode == "plan" {
        return "plan";
    }
    match runtime_mode {
        "approval-required" => "default",
        "auto-accept-edits" => "acceptEdits",
        "auto" => "auto",
        _ => "bypassPermissions",
    }
}

/// `CLAUDE_BACKGROUND_WAIT_INSTRUCTIONS`.
const BACKGROUND_WAIT_INSTRUCTIONS: &str = "

### Background work you wait on

To wait for a background command or Monitor, call `t3_background_wait` with `taskIds: [\"<id>\"]` before ending your turn. If only the user can end it (a sign-in), add `needsUserAction: true`. Do not mark work you leave running, or PRs.
";

/// `CLAUDE_SEND_TO_USER_INSTRUCTIONS`.
const SEND_TO_USER_INSTRUCTIONS: &str = "
### Text the user must read mid-turn

Text you write before a tool call may reach the user only as a one-line summary. When the user must read something in full before your turn ends, such as a draft, a code block, or what a question you're about to ask refers to, send it with `send_to_user`. Put everything else in your final reply.
";

/// `CLAUDE_BROWSER_INSTRUCTIONS`.
/// `queryPolicyForTurn`: Full access falls back to checked approvals where Claude's settings turn
/// bypass off.
fn policy_mode(start: &RunStartContext, base: &Launch) -> &'static str {
    let wanted = permission_mode(&start.runtime_mode, &start.interaction_mode);
    if wanted != "bypassPermissions" {
        return wanted;
    }
    let Some(config_dir) = super::claude_fork::config_dir(&base.env) else {
        return wanted;
    };
    let available = super::claude_modes::mode_availability(
        &config_dir,
        Path::new(&start.cwd),
        &base.launch_args,
    );
    match (available.bypass_disabled, available.auto_disabled_by) {
        (false, _) => wanted,
        (true, None) => "auto",
        (true, Some(_)) => "default",
    }
}

fn browser_instructions() -> String {
    format!(
        "{} A browser tool that project docs name but that is not installed is no reason to switch: use preview, and do not install it.",
        instructions::BROWSER_TOOL_INSTRUCTIONS.trim()
    )
}

/// The `systemPrompt` append (`makeClaudeQueryOptions`): the runtime notes, and with T3's MCP
/// server the orchestration, background-wait, send-to-user, browser and device guidance.
fn append_system_prompt(
    t3_mcp: bool,
    browser: bool,
    device: bool,
    agent_feedback: &str,
    workspace: &str,
) -> String {
    let mut text = instructions::runtime_instructions(&instructions::RuntimeInstructions {
        harness: "Claude Code",
        agent_feedback: if t3_mcp { agent_feedback } else { "off" },
        pull_request_linking: true,
        workspace,
        ..Default::default()
    });
    if t3_mcp {
        text.push_str(&instructions::orchestration_instructions());
        text.push_str(BACKGROUND_WAIT_INSTRUCTIONS);
        text.push_str(SEND_TO_USER_INSTRUCTIONS);
        if browser {
            text.push_str(&format!("\n{}\n", browser_instructions()));
        }
        if device {
            text.push_str(&format!(
                "\n{}\n",
                instructions::device_instructions_with_tool_search()
            ));
        }
    }
    text
}

/// What starting this session reads from the launch arguments and Claude's settings files.
struct LaunchPlan<'a> {
    base: &'a Launch,
    scope: &'a Scope,
    settings: Option<Map<String, Value>>,
    /// The launch arguments' own system prompt text.
    system_prompt: Vec<String>,
    mode: &'static str,
    forces_tool_search: bool,
}

impl<'a> LaunchPlan<'a> {
    fn read(base: &'a Launch, scope: &'a Scope, start: &RunStartContext) -> Result<Self, String> {
        let cwd = Path::new(&start.cwd);
        let settings = base.launch_args.settings(cwd)?;
        Ok(Self {
            base,
            scope,
            system_prompt: base.launch_args.system_prompt(cwd)?,
            mode: policy_mode(start, base),
            forces_tool_search: claude_launch::Snapshot::read(
                &base.env,
                &start.cwd,
                settings.as_ref(),
            )
            .forces_tool_search(),
            settings,
        })
    }
}

/// `subagentInstructions`: native subagents start from their task, not this session's system
/// prompt, so a `SubagentStart` hook hands them the browser and device guidance.
fn subagent_context(browser: bool, device: bool) -> Option<String> {
    let mut parts = Vec::new();
    if browser {
        parts.push(browser_instructions());
    }
    if device {
        parts.push(instructions::device_instructions_with_tool_search());
    }
    (!parts.is_empty()).then(|| parts.join("\n\n"))
}

/// The Agent SDK version T3 runs Claude through (`CLAUDE_AGENT_SDK_VERSION`, set by the SDK).
pub(crate) const AGENT_SDK_VERSION: &str = "0.3.321";

/// `request_secret` can wait an hour; exceed Claude's default 60 s MCP timeout.
const T3_MCP_TOOL_TIMEOUT_MS: u64 = 65 * 60 * 1000;
/// `CLAUDE_T3_MCP_TOOL_WILDCARD`: T3's tools are pre-approved (`claudeMcpQueryOverrides`).
const T3_MCP_TOOL_WILDCARD: &str = "mcp__t3-code__*";
/// `CLAUDE_BOOT_TIMEOUT`.
const BOOT_TIMEOUT: Duration = Duration::from_secs(5 * 60);
/// `CLAUDE_MCP_REGISTRATION_TIMEOUT`.
const MCP_REGISTRATION_TIMEOUT: Duration = Duration::from_secs(90);

/// T3 Code's own MCP server for a thread, as the `mcp_set_servers` control request carries it.
/// It goes over stdin so the credential stays out of argv and inherited environments.
/// The user's servers come first (`claudeUserMcpServers`); they are not pre-approved.
fn t3_mcp_servers(session: Option<&McpProviderSessionConfig>) -> Option<Value> {
    use crate::host::agent_tools::variable_record;
    let session = session?;
    let mut servers = Map::new();
    for server in &session.tools.servers {
        let transport = &server["transport"];
        let entry = if transport["type"] == "stdio" {
            json!({"type": "stdio", "command": transport["command"], "args": transport["args"],
                "env": variable_record(&transport["env"])})
        } else {
            let mut entry = json!({"type": "http", "url": transport["url"],
                "headers": variable_record(&transport["headers"])});
            // The CLI reads a pre-registered OAuth client from `oauth`.
            if let Some(oauth) = transport.get("oauth").filter(|o| o.is_object()) {
                let mut client = json!({"clientId": oauth["clientId"]});
                if let Some(secret) = oauth["clientSecret"]["value"]
                    .as_str()
                    .filter(|s| !s.is_empty())
                {
                    client["clientSecret"] = json!(secret);
                }
                entry["oauth"] = client;
            }
            entry
        };
        servers.insert(
            server["name"].as_str().unwrap_or_default().to_owned(),
            entry,
        );
    }
    servers.insert(
        "t3-code".into(),
        json!({
            "type": "http",
            "url": session.endpoint,
            "headers": {"Authorization": session.authorization_header},
            "timeout": T3_MCP_TOOL_TIMEOUT_MS,
        }),
    );
    Some(Value::Object(servers))
}

/// What a process runs a selection as: the model's id and its flag settings.
fn compiled(scope: &Scope, selection: &Value) -> (String, Value) {
    let model = selection["model"].as_str().unwrap_or_default();
    let options = &selection["options"];
    (
        scope.api_model(model, options),
        scope.flag_settings(model, options),
    )
}

fn pinned_alias(scope: &Scope, selection: &Value) -> Option<String> {
    let model = selection["model"].as_str().unwrap_or_default();
    scope.pinned_alias(model, &selection["options"])
}

impl ClaudeSession {
    /// Whether this process can run the turn: its permission mode, folders and thinking are fixed
    /// at launch (`queryPolicyKey`, `canApplyClaudeSelectionLive`).
    async fn runs(&self, start: &RunStartContext, mode: &str, scope: &Scope) -> bool {
        if self.requested_mode != mode || self.cwd != start.cwd {
            return false;
        }
        // A changed folder list alone must not end background work, including a finished task
        // whose notification has not arrived yet; a later process picks the folders up.
        if self.workspace != start.workspace
            && !self.runs_background_work()
            && lock(&self.subagents).roster.owed().is_empty()
        {
            return false;
        }
        self.switches_to(scope, &start.run["modelSelection"]).await
    }

    /// `canApplyClaudeSelectionLive`, and a model Claude may only change in the mode it opened in.
    async fn switches_to(&self, scope: &Scope, selection: &Value) -> bool {
        let model = selection["model"].as_str().unwrap_or_default();
        let (wanted, flags) = compiled(scope, selection);
        let settings = scope.selection_settings(model, &selection["options"]);
        let live = self.selection.lock().await;
        let opened = lock(&self.opened_mode).clone();
        self.thinking == settings.get("alwaysThinkingEnabled").cloned()
            && self.pinned_alias == pinned_alias(scope, selection)
            && (live.1.get("effortLevel").is_none() || !flags["effortLevel"].is_null())
            && (live.0 == wanted || opened.is_none_or(|opened| opened == self.requested_mode))
    }

    /// A denied `ExitPlanMode` leaves Claude in plan mode; the next turn puts back the mode it
    /// opened in, or asks when bypass can no longer be restored.
    async fn restore_mode(&self) -> Result<(), ProviderError> {
        let opened = lock(&self.opened_mode).clone();
        let Some(opened) =
            opened.filter(|opened| opened != "plan" && lock(&self.mode).as_deref() == Some("plan"))
        else {
            return Ok(());
        };
        let set = async |mode: &str| {
            self.client
                .control(json!({"subtype": "set_permission_mode", "mode": mode}))
                .await
        };
        let mut restored = opened.as_str();
        let mut answer = set(restored).await;
        if answer.is_err() && restored == "bypassPermissions" {
            restored = "default";
            answer = set(restored).await;
        }
        answer.map_err(|error| failed(error.to_string()))?;
        *lock(&self.mode) = Some(restored.to_owned());
        Ok(())
    }

    /// `applySelectionLive`: a changed selection switches the model if its id changed, then
    /// sends its flag settings.
    async fn apply_selection(&self, scope: &Scope, selection: &Value) -> Result<(), ProviderError> {
        let wanted = compiled(scope, selection);
        let mut live = self.selection.lock().await;
        if *live == wanted {
            return Ok(());
        }
        lock(&self.pending_selection).take();
        // Until Claude took all of it, the next turn sends it again (`queryIdentity: ""`).
        let sets_model = live.0 != wanted.0 || live.1.is_null();
        live.1 = Value::Null;
        // The next usage reads the new model's point.
        lock(&self.compaction_point.tokens).take();
        self.compaction_point.stale.store(true, Ordering::SeqCst);
        if sets_model {
            self.client
                .control(json!({"subtype": "set_model", "model": wanted.0}))
                .await
                .map_err(|error| failed(error.to_string()))?;
        }
        self.client
            .control(json!({"subtype": "apply_flag_settings", "settings": wanted.1}))
            .await
            .map_err(|error| failed(error.to_string()))?;
        *live = wanted;
        Ok(())
    }

    /// `applySelectionBeforeWake`: a wake may be in flight, which a failed or unanswered change
    /// must not cost.
    async fn apply_selection_before_wake(&self, scope: &Scope, selection: &Value) {
        let applied = tokio::time::timeout(
            LIVE_SELECTION_TIMEOUT,
            self.apply_selection(scope, selection),
        );
        match applied.await {
            Ok(Ok(())) => {}
            Ok(Err(error)) => {
                eprintln!("provider: Claude did not take the changed selection: {error}");
            }
            Err(_) => eprintln!("provider: Claude did not answer the changed selection"),
        }
    }
}

/// The SDK's argv for this session (`ProcessTransport`'s flag order).
fn session_args(
    start: &RunStartContext,
    plan: &LaunchPlan,
    attachments: &str,
    native_id: &str,
    resume: bool,
    head: Option<&str>,
    t3_mcp: bool,
    tools: Option<&crate::mcp::sessions::McpTools>,
) -> Vec<String> {
    let launch = &plan.base.launch_args;
    let options = &start.run["modelSelection"]["options"];
    let selection = plan.scope.selection_settings(start.model(), options);
    let summaries =
        selection.get("alwaysThinkingEnabled") != Some(&json!(false)) && !launch.omits_thinking();
    let mut args = stream_json_args();
    if summaries {
        args.push("--thinking=adaptive".into());
        args.push("--thinking-display=summarized".into());
    }
    if let Some(effort) = plan.scope.effort(start.model(), options) {
        args.push(format!("--effort={effort}"));
    }
    args.push(format!(
        "--model={}",
        plan.scope.api_model(start.model(), options)
    ));
    args.push("--permission-prompt-tool=stdio".into());
    if resume {
        args.push(format!("--resume={native_id}"));
    }
    if t3_mcp {
        args.push(format!("--allowedTools={T3_MCP_TOOL_WILDCARD}"));
    }
    args.push("--tools=default".into());
    let mode = launch.permission_mode().unwrap_or(plan.mode);
    args.push(format!("--permission-mode={mode}"));
    if plan.mode == "bypassPermissions" {
        args.push("--allow-dangerously-skip-permissions".into());
    }
    args.push("--include-partial-messages".into());
    for directory in std::iter::once(start.cwd.as_str())
        .chain(start.workspace.extra_roots.iter().map(String::as_str))
        .chain([attachments])
        .chain(launch.directories())
    {
        args.push(format!("--add-dir={directory}"));
    }
    for directory in launch.plugin_directories() {
        args.push(format!("--plugin-dir={directory}"));
    }
    if let Some(head) = head {
        args.push(format!("--resume-session-at={head}"));
    }
    if !resume {
        args.push(format!("--session-id={native_id}"));
    }
    args.extend(launch.extra(summaries));
    // `claudeToolSwitchSettings`: the flag-settings layer outranks the user's and project's
    // settings files, so skills and the agent's own servers switched off stay off.
    let mut switches = Map::new();
    if let Some(tools) = tools {
        if !tools.disabled_skills.is_empty() {
            let off = tools
                .disabled_skills
                .iter()
                .map(|name| (name.clone(), json!("off")));
            switches.insert("skillOverrides".into(), Value::Object(off.collect()));
        }
        if !tools.disabled_agent_mcp_servers.is_empty() {
            let denied = tools
                .disabled_agent_mcp_servers
                .iter()
                .map(|name| json!({"serverName": name}));
            switches.insert("deniedMcpServers".into(), denied.collect());
        }
    }
    let mut settings = claude_launch::with_thread_settings(plan.settings.as_ref(), switches);
    settings.extend(selection);
    let mut env = Map::new();
    // Claude Code would expand a custom model named like one of its aliases to its own model.
    if let Some(model) = pinned_alias(plan.scope, &start.run["modelSelection"]) {
        let name = format!("ANTHROPIC_DEFAULT_{}_MODEL", model.to_uppercase());
        env.insert(name, json!(model));
    }
    // Claude Code ranks this variable above the `autoCompactWindow` setting.
    if let Ok(window) = plan.base.auto_compact_window.parse::<i64>() {
        settings.insert("autoCompactWindow".into(), json!(window));
        env.insert(
            "CLAUDE_CODE_AUTO_COMPACT_WINDOW".into(),
            json!(plan.base.auto_compact_window),
        );
    }
    if plan.forces_tool_search {
        env.insert("ENABLE_TOOL_SEARCH".into(), json!("true"));
    }
    if !env.is_empty() {
        let own = settings
            .entry("env")
            .or_insert_with(|| Value::Object(Map::new()));
        if let Value::Object(own) = own {
            own.extend(env);
        }
    }
    if summaries {
        settings.insert("showThinkingSummaries".into(), json!(true));
    }
    if !settings.is_empty() {
        args.extend(["--settings".into(), Value::Object(settings).to_string()]);
    }
    args
}

/// `getNativeConversationHeadId`: the message a rewound conversation resumes at.
fn conversation_head(start: &RunStartContext) -> Option<&str> {
    let head = &start.provider_thread["nativeConversationHeadRef"];
    if head["driver"] != claude_adapter::DRIVER {
        return None;
    }
    head["nativeId"].as_str()
}

const REPLACES_BACKGROUND_WORK: &str = "Claude is still running background agents or commands, and this model or setting change would end them. Wait for them to finish, or press Stop, then send the message again.";

pub struct ClaudeSession {
    pub(super) client: Arc<StreamJsonClient>,
    thread_id: String,
    /// The native session the CLI is on, and the ones it was on before (`clearedNativeSessions`):
    /// /clear moves a live process to a new session id.
    native_id: Mutex<String>,
    left_native_ids: Mutex<Vec<String>>,
    /// The live selection: the API model id and the flag settings last applied.
    pub(super) selection: tokio::sync::Mutex<(String, Value)>,
    /// `alwaysThinkingEnabled` as launched; only a new process changes it.
    thinking: Option<Value>,
    pinned_alias: Option<String>,
    payload: Value,
    inbound: tokio::sync::Mutex<super::stream_json::Inbound>,
    active: Mutex<Option<Arc<ActiveTurn>>>,
    /// The startup phase last reported (`reportedStartupPhase`); cleared once a turn runs.
    phase: Mutex<Option<&'static str>>,
    /// Turns started; the idle stop only fires if none started since.
    turns: AtomicU64,
    last_activity: Mutex<tokio::time::Instant>,
    resumed: bool,
    /// The CLI was closed (Stop closes the query); the next turn resumes in a new process.
    pub(super) process_gone: std::sync::atomic::AtomicBool,
    /// T3 closed the CLI, so its end is no crash (`ClaudeLiveQueryContext.stopping`).
    stopping: std::sync::atomic::AtomicBool,
    /// The ledger this process's next result grows from.
    ledger: Mutex<Option<claude_adapter::Ledger>>,
    /// The process sent its first `init` (`receivedInit`).
    received_init: std::sync::atomic::AtomicBool,
    /// The process sent anything at all, so its exit is not a failed start.
    answered: std::sync::atomic::AtomicBool,
    /// How this CLI echoes prompt uuids (`promptEchoMode`).
    echo_mode: Mutex<super::claude_echo::EchoMode>,
    /// This process's hold on the thread's MCP credential, released when the CLI ends.
    mcp: Mutex<Option<McpLease>>,
    /// The `SubagentStart` hook's callback id and the context it answers with.
    subagent_hook: Option<(String, String)>,
    /// The Stop hook's callback id.
    stop_hook: String,
    /// The wakeup and cron jobs this process holds.
    schedule: super::claude_goals::SharedSchedule,
    /// MCP requests allowed for the session, by server and message
    /// (`mcpElicitationSessionGrants`).
    grants: Mutex<HashSet<(String, String)>>,
    /// Claude predicts the user's next message after each result (`promptSuggestions`).
    suggests: bool,
    /// Frames read between turns, for the next turn in order.
    stash: Mutex<std::collections::VecDeque<Value>>,
    /// Tells the between-turns reader a turn needs the stream back.
    turn_wanted: tokio::sync::Notify,
    /// The session's subagents (`sessionSubagentsByTaskId`), lent to each turn while it runs.
    subagents: Mutex<super::claude_subagents::Registry>,
    /// The registry's running tasks, reachable while a turn has it.
    running: super::claude_transcripts::Running,
    /// The last finished turn: a running subagent's frames read while idle still belong to it.
    settled: Mutex<Option<ClaudeTurn>>,
    /// `awaitBackgroundTasks` calls for whichever reader holds the roster: the running turn,
    /// or the between-turns reader.
    waits: Mutex<Vec<WaitRequest>>,
    /// A model picked while a turn ran, for the wakes after it (`pendingSelection`).
    pub(super) pending_selection: Mutex<Option<Value>>,
    /// Offered wakes no run will take, for the same reader.
    unwanted_wakes: Mutex<Vec<u64>>,
    wait_ready: tokio::sync::Notify,
    pub(super) cwd: String,
    /// The folder list it was told and granted at launch.
    workspace: ThreadWorkspace,
    /// Where the CLI's commands write their output, and the ones being read (`taskOutputTails`).
    output_root: PathBuf,
    tails: Mutex<super::claude_output_tail::Tails>,
    /// The permission mode the CLI was launched in, and the one its first `init` reported.
    requested_mode: &'static str,
    opened_mode: Mutex<Option<String>>,
    /// A server its last `init` listed may still need a sign-in (`checkMcpSignIns`).
    check_sign_ins: std::sync::atomic::AtomicBool,
    /// The CLI describes and reads the apps its MCP tools show (`claudeSupportsMcpApps`).
    shows_apps: std::sync::atomic::AtomicBool,
    /// The mode the CLI last reported: an approved `EnterPlanMode` leaves it in plan mode.
    mode: Mutex<Option<String>>,
    /// The title the native session last took (`appliedSessionTitles`); `claude --resume` shows it.
    applied_title: Mutex<Option<String>>,
    scope: Mutex<Arc<Scope>>,
    pub(super) copy: super::claude_compaction::CopyLaunch,
    pub(super) compaction_point: super::claude_compaction::Point,
    /// The message the last turn ended on, while it is the newest and completed
    /// (`settledTurnByNativeThread`).
    pub(super) settled_cursor: Mutex<Option<String>>,
}

impl ClaudeSession {
    /// The catalogue its last turn used.
    pub(super) fn scope(&self) -> Arc<Scope> {
        lock(&self.scope).clone()
    }

    /// The live process runs this model selection as it is.
    pub(super) async fn runs_selection(&self, selection: &Value) -> bool {
        lock(&self.pending_selection).is_none()
            && *self.selection.lock().await == compiled(&self.scope(), selection)
    }

    /// Closing the process now would drop what it still owes the agent, such as an idle task
    /// outcome waiting for its wake turn.
    pub(super) fn owes_work(&self) -> bool {
        lock(&self.active).is_some()
            || self.has_pending_background_work()
            || !lock(&self.subagents).roster.owed().is_empty()
    }

    /// `closeLiveQueryForNativeThread`: ends the CLI; the next turn opens a new process, whose
    /// launch the returned event shows (`nextTurnLaunches`).
    pub(super) async fn close_process(&self) -> Option<Event> {
        if self.process_gone.swap(true, Ordering::Relaxed) {
            return None;
        }
        self.close().await;
        *lock(&self.phase) = Some("launch");
        Some(phase_event(&self.thread_id, &self.payload, Some("launch")))
    }

    fn native_id(&self) -> String {
        lock(&self.native_id).clone()
    }

    /// `adoptNativeSessionId`: `init` named another native session than the one T3 opened.
    fn adopt_native_id(&self, providers: &Providers, native_id: &str) {
        let left = std::mem::replace(&mut *lock(&self.native_id), native_id.to_owned());
        let mut ledgers = lock(&providers.claude.ledgers);
        if let Some(ledger) = ledgers.remove(&left) {
            ledgers.insert(native_id.to_owned(), ledger);
        }
        let mut tasks = lock(&providers.claude.tasks);
        if let Some(list) = tasks.remove(&left) {
            tasks.insert(native_id.to_owned(), list);
        }
        lock(&self.left_native_ids).push(left);
    }

    /// Whether `native_id` is this session under its current or an earlier id.
    fn is_native(&self, native_id: &str) -> bool {
        *lock(&self.native_id) == native_id
            || lock(&self.left_native_ids)
                .iter()
                .any(|left| left == native_id)
    }

    /// Asks the CLI to stop a task; false when it refused or never answered.
    async fn stop_task(&self, task_id: &str) -> bool {
        tokio::time::timeout(
            Duration::from_secs(15),
            self.client
                .control(json!({"subtype": "stop_task", "task_id": task_id})),
        )
        .await
        .is_ok_and(|answer| answer.is_ok())
    }

    /// `applySessionTitle`: renames the native session unless it already has `title`. A failed or
    /// timed-out rename forgets the applied title so the next turn sends it again.
    async fn apply_title(&self, title: &str) {
        if lock(&self.applied_title).as_deref() == Some(title) {
            return;
        }
        let renamed = tokio::time::timeout(
            Duration::from_secs(10),
            self.client
                .control(json!({"subtype": "rename_session", "title": title, "source": "host"})),
        )
        .await
        .is_ok_and(|answer| answer.is_ok());
        *lock(&self.applied_title) = renamed.then(|| title.to_owned());
    }

    /// `normalizeClaudeSessionTitle` of the applied title, for the provider thread's metadata.
    fn shown_title(&self) -> Value {
        lock(&self.applied_title)
            .as_deref()
            .map(str::trim)
            .filter(|title| !title.is_empty())
            .map_or(Value::Null, |title| json!(title))
    }
}

/// One `t3_background_wait` call on this session's roster.
pub struct WaitRequest {
    pub task_ids: Vec<String>,
    pub awaited: bool,
    pub needs_user_action: bool,
    /// The matched task ids and, when none matched, whether one was ever listed.
    pub reply: tokio::sync::oneshot::Sender<(Vec<String>, Option<&'static str>)>,
}

/// Applies the waits queued for this roster and drops the wakes nobody will show; whether the
/// provider thread has to be republished.
fn apply_requests(
    providers: &Arc<Providers>,
    session: &ClaudeSession,
    registry: &mut super::claude_subagents::Registry,
    running_turn: Option<&str>,
) -> bool {
    let mut changed = false;
    for wait in std::mem::take(&mut *lock(&session.waits)) {
        let answer =
            registry
                .roster
                .await_tasks(&wait.task_ids, wait.awaited, wait.needs_user_action);
        changed |= !answer.0.is_empty();
        let _ = wait.reply.send(answer);
    }
    for token in std::mem::take(&mut *lock(&session.unwanted_wakes)) {
        let mut stash = lock(&session.stash);
        let Some((tasks, ended)) = registry.wake.retire(token, &mut stash) else {
            continue;
        };
        registry.roster.retire(&tasks, running_turn);
        changed = true;
        if ended && registry.wake.is_held_in(stash.make_contiguous()) {
            offer_wake(
                providers,
                session,
                registry,
                stash.make_contiguous(),
                &session.thread_id,
            );
        }
    }
    changed
}

/// A wake a continuation run was asked for.
struct OfferedWake {
    providers: std::sync::Weak<Providers>,
    provider_session_id: String,
    token: u64,
}

#[async_trait::async_trait]
impl super::continuations::Waiting for OfferedWake {
    async fn dispatch(
        &self,
        dispatch: futures_util::future::BoxFuture<
            '_,
            Result<i64, crate::orchestration::engine::CommitError>,
        >,
    ) -> Option<Result<i64, crate::orchestration::engine::CommitError>> {
        Some(dispatch.await)
    }

    async fn clear(&self) {
        let Some(providers) = self.providers.upgrade() else {
            return;
        };
        // A CLI that replaced the one that woke took its wake over.
        let sessions = providers.claude.by_session.lock().await;
        if let Some(session) = sessions.get(&self.provider_session_id) {
            lock(&session.unwanted_wakes).push(self.token);
            session.wait_ready.notify_one();
        }
    }

    fn clears_unstarted(&self) -> bool {
        true
    }
}

impl ClaudeSession {
    /// Ends the subagents a closed CLI ran, on the turn that last ran.
    fn end_subagents(&self, interrupted: bool) -> Vec<Event> {
        let mut registry = lock(&self.subagents);
        let mut stash = lock(&self.stash);
        let mut settled = lock(&self.settled);
        let Some(turn) = settled.as_mut() else {
            return Vec::new();
        };
        turn.subagents = std::mem::take(&mut *registry);
        let status = if interrupted { "cancelled" } else { "failed" };
        let mut events = turn.end_subagents(status, stash.make_contiguous());
        *registry = std::mem::take(&mut turn.subagents);
        // `thread.background-work.settle` finds them open and has the last word on a Stop.
        for event in &mut events {
            let ends = event.kind == "subagent.updated"
                || (event.kind == "node.updated" && event.payload["kind"] == "subagent");
            if ends && event.payload["status"] == "cancelled" {
                event.payload["status"] = json!("interrupted");
            }
        }
        events
    }

    /// A wake the CLI before this one left is still shown by the run it was offered to.
    fn inherit_wake(&self, previous: &Self) {
        if !previous.is_native(&self.native_id()) {
            return;
        }
        let held = std::mem::take(&mut *lock(&previous.stash));
        lock(&self.subagents).inherit_wake(&mut lock(&previous.subagents), held.len());
        *lock(&self.stash) = held;
    }

    /// The CLI ended by itself while no turn ran: the thread's agent hears what work it lost, and
    /// the next turn resumes the session in a new process.
    async fn exited_idle(&self, engine: &crate::orchestration::engine::Engine) {
        *lock(&self.phase) = Some("launch");
        let mut events = vec![phase_event(&self.thread_id, &self.payload, Some("launch"))];
        let mut effects = Vec::new();
        let context = lock(&self.settled).as_ref().map(|turn| turn.ctx.clone());
        let lost: Vec<Value> = {
            let mut registry = lock(&self.subagents);
            let mut stash = lock(&self.stash);
            let wakes = registry.wake.is_offered();
            let reported: HashSet<String> = stash
                .make_contiguous()
                .iter()
                .filter(|frame| wakes && frame["subtype"] == "task_notification")
                .filter_map(|frame| frame["task_id"].as_str().map(str::to_owned))
                .collect();
            let tasks = registry.roster.published();
            registry.roster.end_turn("", false);
            tasks
                .as_array()
                .into_iter()
                .flatten()
                .filter(|task| {
                    !task["taskId"]
                        .as_str()
                        .is_some_and(|id| reported.contains(id))
                })
                .cloned()
                .collect()
        };
        if let Some(ctx) = context {
            let thread_id = self.thread_id.clone();
            let provider_thread_id = ctx.provider_thread_id.clone();
            let recorded = engine
                .read(move |connection| {
                    let note = crate::orchestration::background_note::lost_work(
                        connection,
                        &thread_id,
                        &provider_thread_id,
                        &lost,
                    )?;
                    let thread = crate::orchestration::sink::read_payload(
                        connection,
                        "orchestration_v2_projection_provider_threads",
                        "provider_thread_id",
                        &provider_thread_id,
                    )?;
                    Ok::<_, rusqlite::Error>((note, thread))
                })
                .await;
            match recorded {
                Ok(((notes, continuations), thread)) => {
                    events.extend(notes);
                    effects.extend(continuations);
                    if let Some(mut thread) = thread.filter(|thread| {
                        thread["pendingBackgroundTasks"]
                            .as_array()
                            .is_some_and(|tasks| !tasks.is_empty())
                    }) {
                        let now = crate::time::now_iso();
                        thread["status"] = json!("idle");
                        thread["pendingBackgroundTasks"] = json!([]);
                        thread["updatedAt"] = json!(now);
                        events.push(
                            Event::new(&self.thread_id, "provider-thread.updated", &now, thread)
                                .run(Some(&ctx.run_id))
                                .node(Some(&ctx.root_node_id))
                                .instance(Some(&ctx.instance_id))
                                .driver(Some("claudeAgent")),
                        );
                    }
                }
                Err(error) => eprintln!("claude: lost work not read: {error}"),
            }
        }
        events.extend(self.end_subagents(false));
        if let Err(error) = engine.write(events, effects).await {
            eprintln!("claude: failed to record the CLI's exit: {error}");
        }
    }

    /// Closes the CLI; the credential it held ends with it.
    async fn close(&self) {
        self.stopping.store(true, Ordering::Relaxed);
        self.client.close().await;
        lock(&self.mcp).take();
    }
}

struct ActiveTurn {
    model_selection: Value,
    provider_turn_id: String,
    interrupt: mpsc::UnboundedSender<()>,
    pending: Mutex<HashMap<String, Pending>>,
    thread_id: String,
    run_id: String,
    instance_id: String,
    /// The prompt's uuid; a continuation sends none.
    prompt_uuid: Option<String>,
    /// Claude's own continuation of a stopped turn: whatever it does first belongs to this turn.
    continues: bool,
    /// Steers Claude has not started yet (`pendingSteers`).
    steers: Mutex<Vec<Steer>>,
    /// Every steer sent this turn, read or not (`steerUuids`).
    steer_uuids: Mutex<HashSet<String>>,
    /// A steer was sent this turn (`steeredTurns`).
    steered: std::sync::atomic::AtomicBool,
    root_node_id: String,
    /// The provider thread as the turn last published it; steers grow its attachment budget.
    provider_thread: Mutex<Value>,
    /// Digests of the MCP app notes this turn's prompt and steers carry (`appContextOffered`).
    app_notes: Mutex<Option<Value>>,
}

impl ActiveTurn {
    /// The conversation is gone or compacted, and the app notes it held with it.
    fn forget_app_notes(&self) {
        *lock(&self.app_notes) = None;
        if let Some(metadata) = lock(&self.provider_thread)["nativeMetadata"].as_object_mut() {
            metadata.shift_remove(DELIVERED_NOTES);
        }
    }
}

struct Steer {
    uuid: String,
    message_id: String,
    text: String,
    /// The app notes it carries, and those offered before it.
    app_notes: Option<(Value, Option<Value>)>,
}

#[derive(Default)]
pub struct Sessions {
    by_session: tokio::sync::Mutex<HashMap<String, Arc<ClaudeSession>>>,
    /// Each Claude session's model ledger, kept across its processes (`modelLedgers`).
    ledgers: Mutex<HashMap<String, claude_adapter::Ledger>>,
    /// Native sessions already told Auto is unavailable (`announcedAutoFallbacks`).
    auto_fallbacks: Mutex<HashSet<String>>,
    /// Threads already told Full access runs with approvals (`announcedBypassDowngrades`).
    bypass_downgrades: Mutex<HashSet<String>>,
    /// The MCP sign-ins each thread was already told about (`announcedMcpSignIns`).
    sign_ins: Mutex<HashSet<(String, String)>>,
    /// Native sessions Claude could not find (`missingNativeThreads`).
    missing: Mutex<HashSet<String>>,
    /// The records of sessions whose process never opened, for the next turn that opens one.
    unopened: Mutex<HashMap<String, Value>>,
    /// Context windows Claude Code reported, per instance and model.
    windows: Mutex<HashMap<(String, String), i64>>,
    latest_plans: claude_adapter::LatestPlans,
    /// Each native thread's task list, until its session is released.
    tasks: Mutex<HashMap<String, claude_tasks::SharedList>>,
}

impl Sessions {
    /// `claudeContextWindow`: the catalogue's, else what Claude Code reported for the model. It
    /// may report a `[1m]` id without that suffix.
    pub(super) fn model_window(
        &self,
        scope: &Scope,
        instance_id: &str,
        selection: &Value,
    ) -> Option<i64> {
        let model = selection["model"].as_str().unwrap_or_default();
        scope
            .context_window(model, &selection["options"])
            .or_else(|| {
                let id = scope.own_model(model, &selection["options"]);
                let windows = lock(&self.windows);
                let of = |id: &str| {
                    windows
                        .get(&(instance_id.to_owned(), id.to_owned()))
                        .copied()
                };
                let short = id.len().checked_sub("[1m]".len());
                let short = short.filter(|at| {
                    id.get(*at..)
                        .is_some_and(|suffix| suffix.eq_ignore_ascii_case("[1m]"))
                });
                of(&id).or_else(|| of(&id[..short?]))
            })
    }

    /// `awaitBackgroundTasks` on a live session; `None` when this adapter has no such session.
    pub async fn await_background_tasks(
        &self,
        provider_session_id: &str,
        task_ids: Vec<String>,
        awaited: bool,
        needs_user_action: bool,
    ) -> Option<tokio::sync::oneshot::Receiver<(Vec<String>, Option<&'static str>)>> {
        let session = self
            .by_session
            .lock()
            .await
            .get(provider_session_id)
            .cloned()?;
        let (reply, answer) = tokio::sync::oneshot::channel();
        lock(&session.waits).push(WaitRequest {
            task_ids,
            awaited,
            needs_user_action,
            reply,
        });
        session.wait_ready.notify_one();
        Some(answer)
    }

    /// `ClaudeAdapterV2.stopTask`: stops one running workflow. `None` when this adapter has no such
    /// session.
    pub async fn stop_workflow(
        &self,
        provider_session_id: &str,
        task_id: &str,
    ) -> Option<Result<(), ProviderError>> {
        let session = self
            .by_session
            .lock()
            .await
            .get(provider_session_id)
            .cloned()?;
        if session.stopping.load(Ordering::Relaxed) || !session.running.stop_workflow(task_id) {
            return Some(Err(failed(
                "No running workflow task belongs to this provider thread",
            )));
        }
        let stopped = session.stop_task(task_id).await;
        if !stopped {
            session.running.forget_stop(task_id);
        }
        Some(if stopped {
            Ok(())
        } else {
            Err(failed("Workflow stop request failed"))
        })
    }

    pub async fn respond(
        &self,
        providers: &Providers,
        provider_session_id: &str,
        request_id: &str,
        decision: Option<&str>,
        feedback: Option<&str>,
        answers: Option<&Map<String, Value>>,
    ) -> Result<bool, ProviderError> {
        let Some(session) = self
            .by_session
            .lock()
            .await
            .get(provider_session_id)
            .cloned()
        else {
            return Ok(false);
        };
        let active = lock(&session.active)
            .clone()
            .ok_or_else(|| failed("No turn is waiting for this answer."))?;
        let pending = lock(&active.pending)
            .remove(request_id)
            .ok_or_else(|| failed(format!("Runtime request {request_id} is not pending.")))?;
        session.settle_elicitation(&providers.mcp.approvals, &pending, decision);
        session
            .client
            .respond(
                &pending.control_id,
                claude_adapter::reply(&pending, decision, feedback, answers),
            )
            .await
            .map_err(|error| failed(error.to_string()))?;
        Ok(true)
    }

    /// Whether this adapter has the session, with or without a CLI running.
    pub(super) async fn has(&self, provider_session_id: &str) -> bool {
        self.by_session
            .lock()
            .await
            .contains_key(provider_session_id)
    }

    /// The session while its CLI is on the native session `native_id`.
    pub(super) async fn live(
        &self,
        provider_session_id: &str,
        native_id: &str,
    ) -> Option<Arc<ClaudeSession>> {
        let sessions = self.by_session.lock().await;
        let session = sessions.get(provider_session_id)?;
        (!session.process_gone.load(Ordering::Relaxed)
            && !session.stopping.load(Ordering::Relaxed)
            && session.native_id() == native_id)
            .then(|| session.clone())
    }

    /// `compactionThreshold`.
    pub(super) async fn compaction_threshold(
        &self,
        provider_session_id: &str,
        native_id: &str,
    ) -> Option<i64> {
        let session = self.live(provider_session_id, native_id).await?;
        *lock(&session.compaction_point.tokens)
    }

    /// Sessions with a live CLI.
    pub async fn live_ids(&self) -> Vec<String> {
        self.by_session
            .lock()
            .await
            .iter()
            .filter(|(_, session)| !session.process_gone.load(Ordering::Relaxed))
            .map(|(id, _)| id.clone())
            .collect()
    }

    /// `steerTurn`: the message goes to the running turn as a prompt Claude reads next.
    pub async fn steer(
        &self,
        providers: &Providers,
        provider_session_id: &str,
        provider_turn_id: &str,
        message: &super::SteerMessage,
    ) -> Option<Result<(), String>> {
        let session = self
            .by_session
            .lock()
            .await
            .get(provider_session_id)
            .cloned()?;
        let Some(active) = lock(&session.active)
            .clone()
            .filter(|active| active.provider_turn_id == provider_turn_id)
        else {
            return Some(Err(format!(
                "Claude provider turn {provider_turn_id} is not the active turn."
            )));
        };
        let notes = super::app_context::of_thread(providers, &active.thread_id).await;
        let (used_bytes, used_pages, delivered) = {
            let thread = lock(&active.provider_thread);
            let used = &thread["nativeMetadata"]["claudeAttachmentBudget"];
            (
                used["bytesUsed"].as_i64().unwrap_or(0),
                used["pagesUsed"].as_i64().unwrap_or(0),
                thread["nativeMetadata"][DELIVERED_NOTES].clone(),
            )
        };
        let scope = session.scope();
        // A selection sent with the steer applies when the running process can switch to it.
        let live_selection = match &message.model_selection {
            Some(selection) if session.switches_to(&scope, selection).await => Some(selection),
            _ => None,
        };
        let user_content = match super::claude_attachments::user_content(
            &providers.engine().config.attachments_dir(),
            &scope.prompt_text(
                live_selection.unwrap_or(&active.model_selection),
                &message.text,
            ),
            &message.attachments,
            used_bytes,
            used_pages,
        ) {
            Ok(content) => content,
            Err(error) => return Some(Err(error)),
        };
        let mut content = user_content.content;
        let offered = lock(&active.app_notes).clone();
        let note_bytes =
            super::app_context::add(&mut content, &notes, offered.as_ref().unwrap_or(&delivered));
        let app_notes = note_bytes.map(|_| (super::app_context::digests(&notes), offered));
        let offers = app_notes.as_ref().map(|(sent, _)| sent.clone());
        let uuid = ids::uuid();
        lock(&active.steers).push(Steer {
            uuid: uuid.clone(),
            message_id: message.message_id.clone(),
            text: message.text.clone(),
            app_notes,
        });
        lock(&active.steer_uuids).insert(uuid.clone());
        active.steered.store(true, Ordering::Relaxed);
        steer_status(
            providers.engine(),
            &active,
            &message.message_id,
            "pending",
            false,
        )
        .await;
        // The steer's bytes count against the session's attachment budget (`persistAttachmentBudget`).
        let thread = {
            let mut thread = lock(&active.provider_thread);
            thread["nativeMetadata"]["claudeAttachmentBudget"] = json!({
                "bytesUsed": used_bytes + user_content.bytes + note_bytes.unwrap_or(0),
                "pagesUsed": used_pages + user_content.pages,
            });
            thread["updatedAt"] = json!(crate::time::now_iso());
            thread.clone()
        };
        let event = Event::new(
            &active.thread_id,
            "provider-thread.updated",
            &crate::time::now_iso(),
            thread,
        )
        .run(Some(&active.run_id))
        .node(Some(&active.root_node_id))
        .instance(Some(&active.instance_id))
        .driver(Some("claudeAgent"));
        if let Err(error) = providers.engine().write(vec![event], Vec::new()).await {
            eprintln!("claude steer budget: {error}");
        }
        if let Some(selection) = live_selection
            && let Err(error) = session.apply_selection(&scope, selection).await
        {
            lock(&active.steers).retain(|steer| steer.uuid != uuid);
            return Some(Err(error.to_string()));
        }
        if offers.is_some() {
            *lock(&active.app_notes) = offers;
        }
        let sent = session
            .client
            .send(
                &json!({"type": "user", "message": {"role": "user", "content": content},
                "parent_tool_use_id": null, "priority": "next", "uuid": uuid}),
            )
            .await;
        Some(sent.map_err(|error| {
            lock(&active.steers).retain(|steer| steer.uuid != uuid);
            error.to_string()
        }))
    }

    /// `interruptTurn`.
    pub async fn interrupt(
        &self,
        engine: &crate::orchestration::engine::Engine,
        provider_session_id: &str,
        provider_turn_id: &str,
    ) -> bool {
        let Some(session) = self
            .by_session
            .lock()
            .await
            .get(provider_session_id)
            .cloned()
        else {
            return false;
        };
        if let Some(active) = lock(&session.active).clone() {
            if active.provider_turn_id == provider_turn_id {
                let _ = active.interrupt.send(());
            }
            return true;
        }
        // Work that outlived its turn runs in the CLI, so Stop ends the process and any wake it
        // had pending; the next turn resumes the session in a new one.
        if !session.process_gone.swap(true, Ordering::Relaxed) {
            session.close().await;
            *lock(&session.phase) = Some("launch");
            let mut events = vec![phase_event(
                &session.thread_id,
                &session.payload,
                Some("launch"),
            )];
            events.extend(session.end_subagents(true));
            if let Err(error) = engine.write(events, Vec::new()).await {
                eprintln!("claude: failed to record the stop: {error}");
            }
        }
        *lock(&session.subagents) = super::claude_subagents::Registry::default();
        lock(&session.stash).clear();
        true
    }

    /// `hasPendingBackgroundWork` of a live session.
    pub(super) async fn has_background_work(&self, provider_session_id: &str) -> bool {
        let sessions = self.by_session.lock().await;
        let session = sessions.get(provider_session_id);
        session.is_some_and(|session| session.has_pending_background_work())
    }

    /// The thread's sessions `has_background_work` holds for.
    pub(super) async fn busy_ids(&self, thread_id: &str) -> Vec<String> {
        self.by_session
            .lock()
            .await
            .iter()
            .filter(|(_, session)| {
                session.thread_id == thread_id && session.has_pending_background_work()
            })
            .map(|(id, _)| id.clone())
            .collect()
    }

    /// `applyModelSelection`: effort and the other flags change at once; a changed model waits for
    /// the running turn to settle, so its run keeps one model.
    pub(super) async fn apply_live_selection(&self, provider_session_id: &str, selection: &Value) {
        let session = self
            .by_session
            .lock()
            .await
            .get(provider_session_id)
            .cloned();
        let Some(session) = session else {
            return;
        };
        let scope = session.scope();
        let live = session.selection.lock().await.clone();
        let wanted = compiled(&scope, selection);
        if live == wanted || !session.switches_to(&scope, selection).await {
            lock(&session.pending_selection).take();
        } else if live.0 != wanted.0 {
            *lock(&session.pending_selection) = Some(selection.clone());
        } else if let Err(error) = session.apply_selection(&scope, selection).await {
            eprintln!("provider: Claude did not take the changed selection: {error}");
        }
    }

    /// `applyThreadTitle`: a live session takes a renamed thread's title at once; any other picks
    /// it up when its next turn starts.
    pub async fn apply_thread_title(
        &self,
        provider_session_id: &str,
        native_id: &str,
        title: &str,
    ) {
        let Some(session) = self
            .by_session
            .lock()
            .await
            .get(provider_session_id)
            .cloned()
        else {
            return;
        };
        if !session.is_native(native_id) || session.process_gone.load(Ordering::Relaxed) {
            return;
        }
        session.apply_title(title).await;
        if let Some(active) = lock(&session.active).as_ref() {
            lock(&active.provider_thread)["nativeMetadata"]["title"] = session.shown_title();
        }
    }

    /// Server shutdown: every CLI is stopped and its session recorded stopped.
    pub async fn shutdown(&self) {
        let sessions: Vec<Arc<ClaudeSession>> = self
            .by_session
            .lock()
            .await
            .drain()
            .map(|(_, s)| s)
            .collect();
        for session in sessions {
            session.close().await;
        }
    }

    /// `closeInstance`: the instance's CLIs stop; their ids, for the release records.
    pub async fn release_instance(&self, instance_id: &str) -> Vec<String> {
        let taken: Vec<(String, Arc<ClaudeSession>)> = {
            let mut sessions = self.by_session.lock().await;
            let ids: Vec<String> = sessions
                .iter()
                .filter(|(_, session)| session.payload["providerInstanceId"] == instance_id)
                .map(|(id, _)| id.clone())
                .collect();
            ids.into_iter()
                .filter_map(|id| sessions.remove(&id).map(|session| (id, session)))
                .collect()
        };
        for (_, session) in &taken {
            session.close().await;
            lock(&self.tasks).remove(&session.native_id());
        }
        taken.into_iter().map(|(id, _)| id).collect()
    }

    /// A rewind closes the thread's CLI (`closeLiveQueryForNativeThread`); the next turn resumes
    /// the session in a new process at the kept head. Refused while a turn runs.
    pub async fn close_for_rewind(
        &self,
        provider_session_id: &str,
        provider_thread_id: &str,
    ) -> Result<Vec<Event>, ProviderError> {
        let Some(session) = self
            .by_session
            .lock()
            .await
            .get(provider_session_id)
            .cloned()
        else {
            return Ok(Vec::new());
        };
        if let Some(active) = lock(&session.active).clone() {
            return Err(failed(format!(
                "Cannot roll back Claude provider thread {provider_thread_id} while provider turn {} is active.",
                active.provider_turn_id
            )));
        }
        Ok(session.close_process().await.into_iter().collect())
    }

    /// `provider-session.detach`: a Claude session serves one thread, so detaching releases its
    /// CLI. `false` when the session is not a Claude session.
    pub async fn detach(&self, provider_session_id: &str) -> bool {
        let Some(session) = self.by_session.lock().await.remove(provider_session_id) else {
            return false;
        };
        session.close().await;
        true
    }
}

/// The session record (`OrchestrationV2ProviderSession`) for this thread's Claude CLI.
fn session_payload(start: &RunStartContext, provider_session_id: &str) -> Value {
    let now = crate::time::now_iso();
    json!({
        "id": provider_session_id,
        "driver": "claudeAgent",
        "providerInstanceId": start.instance_id(),
        "status": "ready",
        "cwd": start.cwd,
        "model": start.model(),
        "capabilities": capabilities(),
        "createdAt": now,
        "updatedAt": now,
        "lastError": null,
    })
}

/// `provider-session.updated` carrying `phase` (`reportStartupPhase`).
fn phase_event(thread_id: &str, payload: &Value, phase: Option<&str>) -> Event {
    let now = crate::time::now_iso();
    let mut payload = payload.clone();
    if let Some(phase) = phase {
        payload["startupPhase"] = json!(phase);
    }
    payload["updatedAt"] = json!(now);
    let instance = str_field(&payload, "providerInstanceId")
        .unwrap_or_default()
        .to_owned();
    Event::new(
        thread_id,
        "provider-session.updated",
        &now,
        canonical_session(payload),
    )
    .driver(Some("claudeAgent"))
    .instance(Some(&instance))
}

/// Spawns the CLI and runs the SDK's `initialize`, reporting the open phase (`launch`, or
/// `resume` for a recorded session) and `mcp` around MCP registration like the TS adapter.
#[allow(clippy::too_many_arguments)]
async fn open_session(
    providers: &Arc<Providers>,
    start: &RunStartContext,
    payload: Value,
    native_id: String,
    resume: bool,
    reported: Option<&'static str>,
    applied_title: Option<String>,
    scope: &Arc<Scope>,
    continues: bool,
) -> Result<Arc<ClaudeSession>, ProviderError> {
    let _installed = providers.installations.hold(start.instance_id()).await;
    let base = launch_base(&instance_entry(
        &providers.engine().config,
        start.instance_id(),
    ));
    let plan = LaunchPlan::read(&base, scope, start).map_err(ProviderError::Known)?;
    let open_phase = if resume { "resume" } else { "launch" };
    let write = |phase| {
        providers.engine().write(
            vec![phase_event(&start.thread_id, &payload, Some(phase))],
            Vec::new(),
        )
    };
    // `reportStartupPhase` skips the phase the session already shows.
    if reported != Some(open_phase) {
        write(open_phase)
            .await
            .map_err(|error| failed(error.to_string()))?;
    }
    // `prepareMcpSession` before the process opens; an issued credential that no process
    // ends up holding is revoked with the failed open.
    let prepared = start.prepare_mcp(providers, true).await;
    let lease = prepared
        .as_ref()
        .map(|(credential, _)| providers.mcp.hold(credential));
    let mcp_servers = t3_mcp_servers(prepared.as_ref().map(|(credential, _)| credential));
    let attachments = providers.engine().config.state_dir.join("attachments");
    let head = conversation_head(start);
    let point = if continues && resume {
        claude_history::resume_point(
            super::claude_fork::config_dir(&base.env).as_deref(),
            &native_id,
            head,
        )
    } else {
        claude_history::ResumePoint::default()
    };
    let args = session_args(
        start,
        &plan,
        &attachments.display().to_string(),
        &native_id,
        resume,
        point.at.as_deref().or(head),
        mcp_servers.is_some(),
        prepared.as_ref().map(|(credential, _)| &credential.tools),
    );
    let mut env = base.env.clone();
    if continues && !point.ends_on_failed_request {
        env.push(("CLAUDE_CODE_RESUME_INTERRUPTED_TURN".into(), "1".into()));
        env.push(("CLAUDE_CODE_RESUME_REASON".into(), "user_resume".into()));
    }
    env.push(("T3CODE_THREAD_ID".into(), start.thread_id.clone()));
    env.push((
        "CLAUDE_CODE_TASK_LIST_ID".into(),
        claude_tasks::list_id(&base.env, &start.thread_id),
    ));
    let snapshot = claude_launch::Snapshot::read(&base.env, &start.cwd, plan.settings.as_ref());
    if start.delegated
        && let Some(ttl) = snapshot.subagent_cache_ttl()
    {
        env.push(("CLAUDE_CODE_PROMPT_CACHE_TTL".into(), ttl));
    }
    if resume {
        // A resumed session's first request would otherwise go out before its MCP servers connect.
        if snapshot
            .instance_env("MCP_CONNECTION_NONBLOCKING")
            .is_none()
        {
            env.push(("MCP_CONNECTION_NONBLOCKING".into(), "0".into()));
        }
        claude_tasks::adopt_session_list(&base.env, &start.cwd, &start.thread_id, &native_id);
    }
    env.push(("CLAUDE_AGENT_SDK_VERSION".into(), AGENT_SDK_VERSION.into()));
    env.push(("CLAUDE_CODE_SDK_READS_SESSION_STATE".into(), "1".into()));
    let (client, inbound) = StreamJsonClient::open(
        &base.binary,
        &args,
        &PathBuf::from(&start.cwd),
        &env,
        Some(&start.thread_id),
    )
    .await
    .map_err(|error| failed(error.to_string()))?;
    let has = |capability: &str| {
        prepared
            .as_ref()
            .is_some_and(|(credential, _)| credential.capabilities.iter().any(|c| c == capability))
    };
    let t3_mcp = mcp_servers.is_some();
    let (browser, device) = (t3_mcp && has("preview"), t3_mcp && has("device"));
    let settings = read_settings(&providers.engine().config.settings_path());
    let feedback = settings
        .get("agentFeedback")
        .and_then(|feedback| feedback.get("mode"))
        .and_then(Value::as_str)
        .unwrap_or("off");
    // Callback ids number the hooks in registration order, as the SDK assigns them.
    let subagent_hook =
        subagent_context(browser, device).map(|context| ("hook_0".to_owned(), context));
    let mut hooks = Map::new();
    if subagent_hook.is_some() {
        hooks.insert(
            "SubagentStart".into(),
            json!([{"hookCallbackIds": ["hook_0"]}]),
        );
    }
    let stop_hook = format!("hook_{}", hooks.len());
    hooks.insert("Stop".into(), json!([{"hookCallbackIds": [&stop_hook]}]));
    let mut initialize = json!({
        "subtype": "initialize",
        "hooks": hooks,
        "appendSystemPrompt": std::iter::once(append_system_prompt(t3_mcp, browser, device, feedback, &start.workspace_instructions()))
            .chain(plan.system_prompt)
            .collect::<Vec<_>>()
            .join("\n\n"),
    });
    if !start.thread_title.is_empty() {
        initialize["title"] = json!(start.thread_title);
    }
    // Delegated threads have no one typing, so they never ask for suggestions.
    let suggestions = settings
        .get("promptSuggestionsEnabled")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let suggests = suggestions && !start.delegated;
    let mut copy_initialize = initialize.clone();
    if let Some(fields) = copy_initialize.as_object_mut() {
        fields.shift_remove("hooks");
    }
    copy_initialize["promptSuggestions"] = json!(false);
    let copy = super::claude_compaction::CopyLaunch {
        binary: base.binary.clone(),
        args,
        env,
        initialize: copy_initialize,
        servers: mcp_servers.clone(),
    };
    initialize["promptSuggestions"] = json!(suggests);
    initialize["supportedDialogKinds"] = json!(["resume_return"]);
    let initialized =
        match tokio::time::timeout(BOOT_TIMEOUT, client.control(initialize)).await {
            Ok(Ok(_)) => Ok(()),
            Ok(Err(_)) => {
                let failure = client.exit_failure(false).await;
                Err(str_field(&failure, "message")
                    .unwrap_or(super::START_FAILED)
                    .to_owned())
            }
            Err(_) => Err("Claude timed out while starting up. Retry the turn; if it keeps failing, check Claude and the server logs.".to_owned()),
        };
    if let Err(message) = initialized {
        client.kill().await;
        if mcp_servers.is_some() {
            let _ = write("mcp").await;
        }
        let _ = write(open_phase).await;
        return Err(ProviderError::Known(message));
    }
    if let Some(servers) = mcp_servers {
        let _ = write("mcp").await;
        let registered = tokio::time::timeout(
            MCP_REGISTRATION_TIMEOUT,
            client.control(json!({"subtype": "mcp_set_servers", "servers": servers})),
        )
        .await;
        let _ = write(open_phase).await;
        // Errors can echo headers: only server names are logged.
        match registered {
            Err(_) => {
                client.kill().await;
                return Err(ProviderError::Known(
                    "Claude timed out while registering its MCP tools. Retry the turn; if it keeps failing, check Claude and the server logs.".to_owned(),
                ));
            }
            Ok(Ok(result)) => {
                let failed: Vec<&String> = result["errors"]
                    .as_object()
                    .map(|errors| errors.keys().collect())
                    .unwrap_or_default();
                if !failed.is_empty() {
                    eprintln!(
                        "claude: MCP servers unavailable for thread {}: {failed:?}",
                        start.thread_id
                    );
                }
            }
            Ok(Err(_)) => {
                eprintln!(
                    "claude: MCP servers unavailable for thread {}: [\"t3-code\"]",
                    start.thread_id
                );
            }
        }
    }
    let ledger = if resume {
        lock(&providers.claude.ledgers).get(&native_id).cloned()
    } else {
        Some(Vec::new())
    };
    let schedule = super::claude_goals::SharedSchedule::default();
    let mut registry = super::claude_subagents::Registry::default();
    registry.roster.schedule = schedule.clone();
    providers.mcp.approvals.shows(start.instance_id());
    Ok(Arc::new(ClaudeSession {
        client,
        thread_id: start.thread_id.clone(),
        native_id: Mutex::new(native_id),
        left_native_ids: Mutex::default(),
        selection: tokio::sync::Mutex::new(compiled(scope, &start.run["modelSelection"])),
        thinking: scope
            .selection_settings(start.model(), &start.run["modelSelection"]["options"])
            .get("alwaysThinkingEnabled")
            .cloned(),
        pinned_alias: pinned_alias(scope, &start.run["modelSelection"]),
        scope: Mutex::new(scope.clone()),
        payload,
        inbound: tokio::sync::Mutex::new(inbound),
        active: Mutex::new(None),
        phase: Mutex::new(Some(open_phase)),
        turns: AtomicU64::new(0),
        resumed: resume,
        process_gone: std::sync::atomic::AtomicBool::new(false),
        stopping: std::sync::atomic::AtomicBool::new(false),
        ledger: Mutex::new(ledger),
        received_init: std::sync::atomic::AtomicBool::new(false),
        answered: std::sync::atomic::AtomicBool::new(false),
        echo_mode: Mutex::default(),
        mcp: Mutex::new(lease),
        subagent_hook,
        stop_hook,
        schedule: schedule.clone(),
        grants: Mutex::default(),
        suggests,
        stash: Mutex::new(std::collections::VecDeque::new()),
        last_activity: Mutex::new(tokio::time::Instant::now()),
        turn_wanted: tokio::sync::Notify::new(),
        running: registry.running.clone(),
        subagents: Mutex::new(registry),
        settled: Mutex::new(None),
        waits: Mutex::new(Vec::new()),
        pending_selection: Mutex::new(None),
        unwanted_wakes: Mutex::new(Vec::new()),
        wait_ready: tokio::sync::Notify::new(),
        cwd: start.cwd.clone(),
        workspace: start.workspace.clone(),
        output_root: super::claude_output_tail::output_root(&base.env, &start.cwd),
        tails: Mutex::default(),
        requested_mode: plan.mode,
        opened_mode: Mutex::new(None),
        check_sign_ins: std::sync::atomic::AtomicBool::new(false),
        shows_apps: std::sync::atomic::AtomicBool::new(false),
        mode: Mutex::new(None),
        applied_title: Mutex::new(applied_title),
        copy,
        compaction_point: super::claude_compaction::Point::default(),
        settled_cursor: Mutex::default(),
    }))
}

/// `ClaudeAdapterV2.forkThread`: copies the source session up to the fork's boundary turn.
fn fork_session(
    providers: &Arc<Providers>,
    start: &RunStartContext,
    fork: &super::native_fork::NativeFork,
) -> Result<super::claude_fork::Forked, String> {
    let source = &fork.source_provider_thread;
    let source_id = str_field(source, "id").unwrap_or_default();
    let source_native = str_field(&source["nativeThreadRef"], "nativeId").ok_or_else(|| {
        format!("Provider thread {source_id} is missing a native Claude session id.")
    })?;
    let base = launch_base(&instance_entry(
        &providers.engine().config,
        start.instance_id(),
    ));
    let config_dir =
        super::claude_fork::config_dir(&base.env).ok_or("Claude has no config directory.")?;
    let recorded = fork_up_to_message_id(fork)?;
    let up_to = recorded.map(|cursor| {
        super::claude_fork::resolve_copied_cursor(
            &config_dir,
            source_native,
            &cursor,
            &HashSet::new(),
        )
        .unwrap_or(cursor)
    });
    super::claude_fork::fork_session(&config_dir, source_native, up_to.as_deref(), None)
}

/// `resolveClaudeForkUpToMessageId`: the boundary turn's SDK message cursor, or the source's
/// head when the boundary is its last turn.
fn fork_up_to_message_id(fork: &super::native_fork::NativeFork) -> Result<Option<String>, String> {
    let Some(turn_id) = fork.provider_turn_id.as_deref() else {
        return Ok(None);
    };
    let source = &fork.source_provider_thread;
    let source_id = str_field(source, "id").unwrap_or_default();
    let mut turns: Vec<&Value> = fork
        .source_provider_turns
        .iter()
        .filter(|turn| turn["providerThreadId"] == source["id"])
        .collect();
    turns.sort_by_key(|turn| turn["ordinal"].as_i64().unwrap_or(0));
    let Some(boundary) = turns
        .iter()
        .position(|turn| str_field(turn, "id") == Some(turn_id))
    else {
        return Err(format!(
            "Cannot fork Claude thread from provider turn {turn_id}: source turn was not found in provider thread {source_id}."
        ));
    };
    if let Some(native) = str_field(&turns[boundary]["nativeTurnRef"], "nativeId")
        .filter(|native| !native.starts_with("turn:"))
    {
        return Ok(Some(native.to_owned()));
    }
    // The head only marks this boundary when no later turn, finished or still running, wrote after it.
    if turns.len() == boundary + 1 {
        let head = &source["nativeConversationHeadRef"];
        if head.is_null() {
            return Ok(None);
        }
        if head["driver"] != claude_adapter::DRIVER {
            return Err(format!(
                "Provider thread {source_id} has a non-Claude native conversation head reference."
            ));
        }
        return head["nativeId"].as_str().map(|id| Some(id.to_owned())).ok_or_else(|| {
            format!(
                "Provider thread {source_id} has a Claude native conversation head reference without a native id."
            )
        });
    }
    // Compaction answers with no message, so its boundary is the turn before it.
    if fork.compacted
        && let Some(cursor) = turns[..boundary]
            .last()
            .and_then(|turn| super::rollback::claude_turn_cursor(turn))
    {
        return Ok(Some(cursor.to_owned()));
    }
    Err(format!(
        "Cannot fork Claude thread from prior provider turn {turn_id}: no SDK assistant message cursor was recorded for that turn."
    ))
}

/// The `provider-turn.start` effect for a Claude run.
pub(crate) async fn start_turn(
    providers: &Arc<Providers>,
    mut start: RunStartContext,
    run_id: &str,
) -> Result<(), ProviderError> {
    let instance_id = start.instance_id().to_owned();
    let provider_session_id = str_field(&start.provider_thread, "providerSessionId")
        .map(str::to_owned)
        .unwrap_or_else(|| super::session_id_for("claudeAgent", &instance_id, &start.thread_id));
    let previous = providers
        .claude
        .by_session
        .lock()
        .await
        .get(&provider_session_id)
        .cloned();
    let gone = previous
        .as_ref()
        .is_none_or(|session| session.process_gone.load(Ordering::Relaxed));
    if let Some(native) = start.provider_thread["nativeThreadRef"]["nativeId"]
        .as_str()
        .filter(|_| gone)
    {
        if lock(&providers.claude.missing).contains(native) {
            return Err(ProviderError::ResumeLost(format!(
                "Claude Code has no conversation {native} to resume."
            )));
        }
        let env = launch_base(&instance_entry(&providers.engine().config, &instance_id)).env;
        if super::claude_fork::config_dir(&env)
            .is_some_and(|dir| super::claude_fork::transcript_is_empty(&dir, native))
        {
            return Err(ProviderError::ResumeLost(format!(
                "Claude Code saved no messages in conversation {native}."
            )));
        }
    }
    // A fork's first run forks the source's Claude session (`loadProviderThread`).
    let mut forked = None;
    if previous.is_none()
        && start.provider_thread["nativeThreadRef"].is_null()
        && let Some(fork) = start.native_fork.clone()
    {
        let attempt = fork
            .eligible
            .then(|| fork_session(providers, &start, &fork));
        match attempt {
            Some(Ok(native)) => forked = Some((fork, native)),
            Some(Err(error)) => {
                // `ProviderAdapterForkThreadError` wraps the cause, so the notice names the thread.
                let failure = format!(
                    "Failed to fork claudeAgent provider thread {}.",
                    str_field(&fork.source_provider_thread, "id").unwrap_or_default()
                );
                if start.will_retry {
                    return Err(failed(format!("{failure} {error}")));
                }
                eprintln!("provider: Starting a native fork in a fresh native session: {error}");
                providers
                    .native_fork_fallback(&mut start, &fork, Some(failure))
                    .await?;
            }
            None => {
                providers
                    .native_fork_fallback(&mut start, &fork, None)
                    .await?;
            }
        }
    }
    if let Some((fork, native)) = &forked {
        start.provider_thread["nativeThreadRef"] = json!({"driver": claude_adapter::DRIVER, "nativeId": native.session_id, "strength": "strong"});
        // Native forks keep document and image history, so they inherit the source's full budget.
        let mut metadata = Map::new();
        if let Some(head) = &native.head_message_id {
            metadata.insert("forkHeadMessageId".into(), json!(head));
        }
        let budget = &fork.source_provider_thread["nativeMetadata"]["claudeAttachmentBudget"];
        if !budget.is_null() {
            metadata.insert("claudeAttachmentBudget".into(), budget.clone());
        }
        start.provider_thread["nativeMetadata"] = if metadata.is_empty() {
            Value::Null
        } else {
            Value::Object(metadata)
        };
    }
    let start = start;
    let thread_native = start.provider_thread["nativeThreadRef"]["nativeId"].as_str();
    // A rewind to the thread start gives the thread a new, empty native session.
    let reset = previous
        .as_ref()
        .is_some_and(|session| thread_native.is_some_and(|native| !session.is_native(native)));
    let head = conversation_head(&start);
    let open = previous
        .as_ref()
        .is_some_and(|session| !session.process_gone.load(Ordering::Relaxed));
    // A pinned head decides where a fresh process resumes.
    let mut live = previous.clone().filter(|session| {
        !start.recover && !reset && head.is_none() && !session.process_gone.load(Ordering::Relaxed)
    });
    let mut blocked = false;
    let scope = {
        let instance = instance_entry(&providers.engine().config, &instance_id);
        let cwd = Path::new(&start.cwd);
        let launch = launch_base(&instance).launch_args.settings(cwd);
        let launch = launch.ok().flatten();
        super::claude_routes::scope(&instance_id, &instance, cwd, launch.as_ref()).await
    };
    if let Some(session) = live.clone().filter(|_| !start.provider_continuation) {
        let base = launch_base(&instance_entry(&providers.engine().config, &instance_id));
        if !session
            .runs(&start, policy_mode(&start, &base), &scope)
            .await
        {
            live = None;
            blocked = session.runs_background_work();
        }
    }
    if blocked {
        // Replacing the process would end the work it still runs.
    } else if let Some(stale) = previous
        .as_ref()
        .filter(|session| live.is_none() && !session.process_gone.load(Ordering::Relaxed))
    {
        stale.process_gone.store(true, Ordering::Relaxed);
        stale.close().await;
    } else if let Some(closing) = previous.as_ref().filter(|_| live.is_none()) {
        // Stop may still be waiting for this CLI to exit.
        closing.close().await;
    }
    let recorded = if start.recover {
        None
    } else if reset {
        thread_native.map(str::to_owned)
    } else {
        previous
            .as_ref()
            .map(|session| session.native_id())
            .or_else(|| thread_native.map(str::to_owned))
    };
    let resumable = recorded.is_some()
        && (!reset || head.is_some() || start.provider_turn_ordinal > 1 || forked.is_some());
    let native_id = recorded.unwrap_or_else(ids::uuid);
    let unopened = lock(&providers.claude.unopened).remove(&provider_session_id);
    let known = previous.is_some() || unopened.is_some();
    let payload = previous
        .as_ref()
        .map(|session| session.payload.clone())
        .or(unopened)
        .unwrap_or_else(|| session_payload(&start, &provider_session_id));
    // With no CLI running the record shows the next turn's `launch` (`nextTurnLaunches`).
    let mut shown = payload.clone();
    if !open {
        shown["startupPhase"] = json!("launch");
    }
    let attached = (!known).then(|| {
        let record = canonical_session(payload.clone());
        session_events(&start.thread_id, "claudeAgent", &instance_id, &record, true).remove(0)
    });
    if super::background_compaction::nothing_to_compact(providers, &start, run_id, attached).await?
    {
        if previous.is_none() {
            lock(&providers.claude.unopened).insert(provider_session_id, payload);
        }
        return Ok(());
    }
    let handoffs = providers
        .prepare_handoffs(&start, &native_id, true, false)
        .await?;
    // Claude continues a stopped turn only as it loads the session, so a live process makes way.
    let continues = handoffs.resumes_natively(&start, true);
    if continues && let Some(session) = live.take() {
        blocked = session.runs_background_work();
        if !blocked {
            session.process_gone.store(true, Ordering::Relaxed);
            session.close().await;
        }
    }
    let resume = live.is_none() && resumable;
    let prompt = scope.prompt_text(&start.run["modelSelection"], &handoffs.prompt(&start.text));
    // The prompt's encoded size (and any images or PDFs) counts against Claude's attachment budget.
    let used = &start.provider_thread["nativeMetadata"]["claudeAttachmentBudget"];
    let (used_bytes, used_pages) = (
        used["bytesUsed"].as_i64().unwrap_or(0),
        used["pagesUsed"].as_i64().unwrap_or(0),
    );
    let mut user_content = if continues {
        super::claude_attachments::UserContent::text(claude_history::RESUME_PROMPT)
    } else {
        super::claude_attachments::user_content(
            &providers.engine().config.attachments_dir(),
            &prompt,
            &start.attachments,
            used_bytes,
            used_pages,
        )
        .map_err(failed)?
    };
    let delivered = start.provider_thread["nativeMetadata"][DELIVERED_NOTES].clone();
    let mut app_notes = None;
    if !start.provider_continuation && !continues {
        let notes = super::app_context::of_thread(providers, &start.thread_id).await;
        if let Some(bytes) = super::app_context::add(&mut user_content.content, &notes, &delivered)
        {
            user_content.bytes += bytes;
            app_notes = Some(super::app_context::digests(&notes));
        }
    }
    let title = start.thread_title.clone();
    let mut events = session_events(
        &start.thread_id,
        "claudeAgent",
        &instance_id,
        &canonical_session(shown),
        !known,
    );
    let forked_thread = forked.is_some();
    let fresh = start.provider_thread["nativeThreadRef"]["nativeId"].is_null();
    let (started, begun) = begin_run(
        &start,
        run_id,
        "claudeAgent",
        &provider_session_id,
        &native_id,
        |thread| {
            // A fork's thread is the one `forkThread` returned (`makeProviderThread`): no title,
            // goal or background tasks yet.
            if forked_thread {
                if let Some(fields) = thread.as_object_mut() {
                    fields.remove("goal");
                    fields.remove("pendingBackgroundTasks");
                }
            } else if fresh {
                // `ensureThread` titles the session it creates; a recorded one keeps its metadata.
                thread["nativeMetadata"]["title"] = json!(title);
            }
            handoffs.shape_running_thread(&start, thread, true);
        },
    );
    let mut begun = begun;
    if let Some((fork, _)) = &forked {
        begun.insert(1, fork.consumed_event(&start, &started.provider_thread));
    }
    events.extend(begun);
    handoffs.place_recovery_item(&start, run_id, &mut events);
    providers
        .engine()
        .write(events, Vec::new())
        .await
        .map_err(|error| failed(error.to_string()))?;
    providers
        .engine()
        .write(handoffs.marked(&start, run_id, "pending"), Vec::new())
        .await
        .map_err(|error| failed(error.to_string()))?;
    let session = match live {
        Some(session) => session,
        None => {
            let reported = previous.as_ref().and_then(|session| *lock(&session.phase));
            // A new session's spawn applies the title; a resume keeps the session's stored one.
            let applied_title = if resume {
                previous
                    .as_ref()
                    .filter(|session| session.is_native(&native_id))
                    .and_then(|session| lock(&session.applied_title).clone())
                    .or_else(|| {
                        str_field(&start.provider_thread["nativeMetadata"], "title")
                            .map(str::to_owned)
                    })
            } else {
                Some(start.thread_title.clone())
            };
            let session = if blocked {
                Err(ProviderError::Known(REPLACES_BACKGROUND_WORK.to_owned()))
            } else {
                open_session(
                    providers,
                    &start,
                    payload.clone(),
                    native_id.clone(),
                    resume,
                    reported,
                    applied_title,
                    &scope,
                    continues,
                )
                .await
            };
            let session = match session {
                Ok(session) => {
                    if let Some(previous) = &previous {
                        *lock(&session.grants) = std::mem::take(&mut *lock(&previous.grants));
                        session.inherit_wake(previous);
                    }
                    session
                }
                // The run is already running: `startRootRun`'s failed terminal settles it.
                Err(error) => {
                    eprintln!("provider: claude session failed to open: {error}");
                    let message = match &error {
                        ProviderError::Known(message) => message,
                        _ => super::START_FAILED,
                    };
                    if message == super::stream_json::CONVERSATION_NOT_FOUND {
                        lock(&providers.claude.missing).insert(native_id);
                    }
                    if previous.is_none() {
                        lock(&providers.claude.unopened).insert(provider_session_id, payload);
                    }
                    return super::record_failed_start(providers.engine(), &started, message).await;
                }
            };
            providers
                .claude
                .by_session
                .lock()
                .await
                .insert(provider_session_id.clone(), session.clone());
            session
        }
    };
    let generation = session.turns.fetch_add(1, Ordering::Relaxed) + 1;
    session.compaction_point.stale.store(true, Ordering::SeqCst);
    *lock(&session.scope) = scope.clone();
    let selection = &start.run["modelSelection"];
    if !start.provider_continuation {
        session
            .apply_selection(&scope, selection)
            .await
            .map_err(|error| failed(error.to_string()))?;
    } else if session.switches_to(&scope, selection).await {
        // The wake already runs on the CLI's model; this is for the ones after it.
        session.apply_selection_before_wake(&scope, selection).await;
    }
    session.restore_mode().await?;
    session.apply_title(&start.thread_title).await;
    // Stop arrived while the CLI opened and already settled the run: the prompt is dropped.
    if run_settled(providers.engine(), run_id).await {
        schedule_idle_stop(providers.clone(), session, provider_session_id, generation);
        return Ok(());
    }
    // The prompt carries the history from here on (Node records it once `startTurn` returns,
    // before the turn's first frame).
    providers
        .engine()
        .write(handoffs.marked(&start, run_id, "inline"), Vec::new())
        .await
        .map_err(|error| failed(error.to_string()))?;
    let mut events = Vec::new();
    // Claude's first frame after the prompt clears the startup phase.
    let clears_phase = lock(&session.phase).take().is_some();
    let base = launch_base(&instance_entry(&providers.engine().config, &instance_id));
    let ctx = ClaudeContext {
        thread_id: start.thread_id.clone(),
        run_id: run_id.to_owned(),
        root_node_id: started.root_node_id.clone(),
        provider_thread_id: started.provider_thread_id.clone(),
        provider_session_id: provider_session_id.clone(),
        instance_id: instance_id.clone(),
        attempt_id: str_field(&started.attempt, "id")
            .unwrap_or_default()
            .to_owned(),
        provider_turn_ordinal: start.provider_turn_ordinal,
        model: start.model().to_owned(),
        scope: scope.clone(),
        selection: start.run["modelSelection"].clone(),
        context_window: providers.claude.model_window(
            &scope,
            &instance_id,
            &start.run["modelSelection"],
        ),
        latest_plans: providers.claude.latest_plans.clone(),
        auto_compact_window: {
            // An unreadable `--settings` only matters to the next process.
            let settings = base
                .launch_args
                .settings(Path::new(&start.cwd))
                .ok()
                .flatten();
            claude_launch::Snapshot::read(&base.env, &start.cwd, settings.as_ref())
                .auto_compact_window(
                    &base.auto_compact_window,
                    &scope.api_model(start.model(), &start.run["modelSelection"]["options"]),
                )
        },
        tasks: {
            let list_id = claude_tasks::list_id(&base.env, &start.thread_id);
            claude_tasks::Tasks {
                list: lock(&providers.claude.tasks)
                    .entry(session.native_id())
                    .or_default()
                    .clone(),
                directory: claude_tasks::directory(&base.env, &start.cwd, &list_id),
            }
        },
    };
    let mut turn = ClaudeTurn::new(ctx);
    // The reader between turns works on this registry until it let go of the stream; the turn
    // counter already moved, so none starts again.
    session.turn_wanted.notify_waiters();
    drop(session.inbound.lock().await);
    turn.subagents = std::mem::take(&mut *lock(&session.subagents));
    turn.subagents.transcripts = {
        super::claude_fork::config_dir(&base.env).map(|config_dir| {
            super::claude_transcripts::Transcripts {
                config_dir: Path::new(&start.cwd).join(config_dir),
                session_id: lock(&session.native_id).clone(),
            }
        })
    };
    turn.continuation = start.provider_continuation;
    turn.wants_auto = !turn.continuation
        && permission_mode(&start.runtime_mode, &start.interaction_mode) == "auto";
    if !turn.continuation {
        turn.subagents.wake.start_user_turn();
    }
    turn.outcome.overage_model = providers.status.claude_overage_model(&instance_id);
    turn.outcome.compact_command =
        start.attachments.is_empty() && start.raw_text.trim().to_lowercase() == "/compact";
    turn.outcome.signed_out = {
        let config_dir = base
            .env
            .iter()
            .rev()
            .find(|(name, _)| name == "CLAUDE_CONFIG_DIR")
            .map(|(_, dir)| dir.clone())
            .or_else(|| std::env::var("CLAUDE_CONFIG_DIR").ok());
        super::claude_outcome::signed_out_message(config_dir.as_deref(), &start.cwd)
    };
    turn.run_model_selection = start.run["modelSelection"].clone();
    turn.app_thread = {
        let thread_id = start.thread_id.clone();
        providers
            .engine()
            .read(move |connection| {
                Ok(crate::orchestration::mutations::load_thread(connection, &thread_id).ok())
            })
            .await
            .ok()
            .flatten()
            .unwrap_or(Value::Null)
    };
    // Claude answers the prompt at once (command lifecycle frames), so T3 records the cleared
    // phase before the turn it opened.
    if clears_phase {
        events.push(phase_event(&start.thread_id, &session.payload, None));
    }
    if !turn.continuation
        && session.requested_mode != "bypassPermissions"
        && permission_mode(&start.runtime_mode, &start.interaction_mode) == "bypassPermissions"
        && lock(&providers.claude.bypass_downgrades).insert(start.thread_id.clone())
    {
        events.push(turn.notice(
            "bypass-policy-downgrade",
            "T3 could not confirm Claude bypass permissions here, so Full access is running with approval checks.",
        ));
    }
    // An init that arrived before this turn attached, as on a reused session.
    if let Some(notice) = auto_fallback_notice(providers, &session, turn.wants_auto) {
        events.push(turn.notice("auto-mode-unavailable", &notice));
    }
    events.push(turn.started_event());
    // A continuation sends no prompt, so its budget and thread stay as they were.
    let (sent_bytes, sent_pages) = if turn.continuation {
        (0, 0)
    } else {
        (user_content.bytes, user_content.pages)
    };
    let mut thread = started.provider_thread.clone();
    let fork_head = thread["nativeMetadata"]["forkHeadMessageId"].clone();
    thread["nativeMetadata"] = json!({"title": session.shown_title(),
        "claudeAttachmentBudget": {"bytesUsed": used_bytes + sent_bytes,
            "pagesUsed": used_pages + sent_pages}});
    if !fork_head.is_null() {
        thread["nativeMetadata"]["forkHeadMessageId"] = fork_head;
    }
    if !delivered.is_null() {
        thread["nativeMetadata"][DELIVERED_NOTES] = delivered;
    }
    // A thread that never had a goal stores none.
    if thread.get("goal").is_none() {
        thread["goal"] = Value::Null;
    }
    let stored = thread["pendingBackgroundTasks"].take();
    thread["pendingBackgroundTasks"] = turn.subagents.roster.published_over(&stored);
    thread["updatedAt"] = json!(crate::time::now_iso());
    let thread = crate::orchestration::commands::canonical_provider_thread(thread);
    turn.provider_thread = thread.clone();
    if !turn.continuation {
        events.push(
            started
                .tag(Event::new(
                    &start.thread_id,
                    "provider-thread.updated",
                    &crate::time::now_iso(),
                    thread.clone(),
                ))
                .driver(Some("claudeAgent")),
        );
    }
    providers
        .engine()
        .write(events, Vec::new())
        .await
        .map_err(|error| failed(error.to_string()))?;
    let (interrupt_tx, interrupt_rx) = mpsc::unbounded_channel();
    let active = Arc::new(ActiveTurn {
        model_selection: start.run["modelSelection"].clone(),
        provider_turn_id: turn.ctx.provider_turn_id(),
        interrupt: interrupt_tx,
        pending: Mutex::new(HashMap::new()),
        thread_id: start.thread_id.clone(),
        run_id: run_id.to_owned(),
        instance_id: instance_id.clone(),
        prompt_uuid: (!turn.continuation).then(ids::uuid),
        steers: Mutex::new(Vec::new()),
        steer_uuids: Mutex::default(),
        steered: std::sync::atomic::AtomicBool::new(false),
        root_node_id: turn.ctx.root_node_id.clone(),
        provider_thread: Mutex::new(thread.clone()),
        app_notes: Mutex::new(app_notes),
        continues,
    });
    *lock(&session.active) = Some(active.clone());
    // Frames answering this prompt are the turn's, not the idle reader's.
    session.turn_wanted.notify_waiters();
    if active.prompt_uuid.is_some() {
        session
            .client
            .send(
                &json!({"type": "user", "message": {"role": "user", "content": user_content.content},
                "parent_tool_use_id": null, "uuid": active.prompt_uuid}),
            )
            .await
            .map_err(|error| failed(error.to_string()))?;
    }
    let mut final_thread = started.clone();
    final_thread.provider_thread = thread;
    tokio::spawn(run_turn(
        providers.clone(),
        session,
        active,
        interrupt_rx,
        turn,
        final_thread,
        provider_session_id,
        generation,
    ));
    Ok(())
}

/// `CLAUDE_RESUME_RESTORES_MODEL_LEDGER_VERSION`: resumes restore `modelUsage` from 2.1.280.
fn restores_model_ledger(version: Option<&str>) -> bool {
    let parse = |version: &str| -> Vec<u64> {
        version
            .split(['.', '-', '+'])
            .take(3)
            .map(|part| part.parse().unwrap_or(0))
            .collect()
    };
    version.is_some_and(|version| parse(version) >= vec![2, 1, 280])
}

/// `announceAutoFallback`: Claude says at init whether it runs in Auto; the notice shows once per
/// native session.
fn auto_fallback_notice(
    providers: &Providers,
    session: &ClaudeSession,
    wants_auto: bool,
) -> Option<String> {
    let opened = lock(&session.opened_mode).clone()?;
    if session.requested_mode != "auto"
        || !wants_auto
        || opened == "auto"
        || !lock(&providers.claude.auto_fallbacks).insert(session.native_id())
    {
        return None;
    }
    let base = launch_base(&instance_entry(
        &providers.engine().config,
        session.payload["providerInstanceId"]
            .as_str()
            .unwrap_or_default(),
    ));
    let reason = super::claude_fork::config_dir(&base.env).and_then(|config_dir| {
        super::claude_modes::mode_availability(
            &config_dir,
            Path::new(&session.cwd),
            &base.launch_args,
        )
        .auto_disabled_by
    });
    Some(super::claude_modes::auto_unavailable_notice(reason))
}

/// The ledger growth `ClaudeSession::arrived` measured, kept on the result frame itself.
const GROWTH: &str = "t3LedgerGrowth";

fn growth_of(result: &Value) -> Option<(i64, i64)> {
    Some((result[GROWTH][0].as_i64()?, result[GROWTH][1].as_i64()?))
}

impl ClaudeSession {
    /// What a frame changes when it arrives, however long a turn then holds it.
    fn arrived(&self, providers: &Providers, mut frame: Value) -> Value {
        *lock(&self.last_activity) = tokio::time::Instant::now();
        lock(&self.schedule).track(&frame, lock(&self.active).is_none());
        if frame["type"] == "system"
            && matches!(frame["subtype"].as_str(), Some("init" | "status"))
            && let Some(mode) = frame["permissionMode"].as_str()
        {
            *lock(&self.mode) = Some(mode.to_owned());
        }
        if frame["type"] == "rate_limit_event" {
            let instance = &self.payload["providerInstanceId"];
            let instance = instance.as_str().unwrap_or_default();
            let overage = providers.status.claude_overage_model(instance);
            let info = &frame["rate_limit_info"];
            if let Some(window) = super::claude_usage::reported(info, overage.as_deref()) {
                providers.status.apply_usage(instance, vec![window]);
            }
        }
        if frame["type"] == "result" {
            if let Some((input, output)) = self.record_result(providers, &frame) {
                frame[GROWTH] = json!([input, output]);
            }
        } else if frame["type"] == "system" && frame["subtype"] == "init" {
            if let Some(reported) = str_field(&frame, "session_id")
                && !reported.is_empty()
                && !self.process_gone.load(Ordering::Relaxed)
                && *lock(&self.native_id) != reported
            {
                self.adopt_native_id(providers, reported);
            }
            self.note_servers(providers, &frame["mcp_servers"]);
            let reported = &frame["capabilities"];
            self.shows_apps.store(
                MCP_APP_CAPABILITIES.iter().all(|name| {
                    reported
                        .as_array()
                        .is_some_and(|reported| reported.iter().any(|one| one == name))
                }),
                Ordering::Relaxed,
            );
            if self.received_init.swap(true, Ordering::Relaxed) {
                return frame;
            }
            // Hooks that ran before it may have linked skills into the folder.
            if !self.process_gone.load(Ordering::Relaxed) {
                let instance = self.payload["providerInstanceId"].as_str();
                providers
                    .status
                    .report_change(instance.unwrap_or_default(), &self.cwd);
            }
            *lock(&self.opened_mode) = Some(
                frame["permissionMode"]
                    .as_str()
                    .unwrap_or(self.requested_mode)
                    .to_owned(),
            );
            // An older CLI's resume starts its ledger from zero.
            if self.resumed && !restores_model_ledger(frame["claude_code_version"].as_str()) {
                *lock(&self.ledger) = Some(Vec::new());
            }
        }
        frame
    }

    fn note_servers(&self, providers: &Providers, servers: &Value) {
        let mut announced = lock(&providers.claude.sign_ins);
        let mut waits = false;
        for server in servers.as_array().into_iter().flatten() {
            let name = server["name"].as_str().unwrap_or_default();
            match server["status"].as_str() {
                Some("connected") => {
                    announced.remove(&(self.thread_id.clone(), name.to_owned()));
                }
                // claude.ai connectors the user never connected need a sign-in too.
                Some("pending" | "needs-auth" | "failed") => {
                    waits |= !name.starts_with("claude.ai ");
                }
                _ => {}
            }
        }
        self.check_sign_ins.store(waits, Ordering::Relaxed);
    }

    pub(super) async fn control(
        &self,
        request: Value,
    ) -> Result<Value, super::stream_json::StreamError> {
        self.client.control(request).await
    }

    /// `mcpServerStatus`: this process's MCP servers with their tools.
    pub(super) async fn mcp_servers(&self) -> Result<Vec<Value>, super::stream_json::StreamError> {
        let status = self.control(json!({"subtype": "mcp_status"})).await?;
        Ok(status["mcpServers"].as_array().cloned().unwrap_or_default())
    }

    /// `claudeSupportsMcpApps`.
    pub(super) fn shows_apps(&self) -> bool {
        self.shows_apps.load(Ordering::Relaxed)
    }

    /// `captureClaudeMcpApp`: the `ui://` document a settled MCP call shows, saved as an attachment.
    async fn capture_app(&self, providers: &Providers, name: &str) -> Option<Value> {
        let servers = self.mcp_servers().await.ok()?;
        let (server, tool) = super::mcp_app::claude_tool(&servers, name)?;
        let uri = super::mcp_app::resource_uri(&tool["_meta"])?;
        let read = self
            .client
            .control(json!({"subtype": "mcp_read_resource", "serverName": server, "uri": uri}))
            .await
            .inspect_err(|error| eprintln!("mcp app not read: server={server} {error:?}"))
            .ok()?;
        super::mcp_app::snapshot(
            &providers.engine().config.attachments_dir(),
            &self.thread_id,
            server,
            tool["name"].as_str()?,
            uri,
            &read["contents"],
        )
    }

    /// `announceMcpSignIns`: Claude reports a server that needs a sign-in only in its status, which
    /// settles after start.
    async fn sign_in_notices(&self, providers: &Providers, turn: &ClaudeTurn) -> Vec<Event> {
        if !self.check_sign_ins.load(Ordering::Relaxed) {
            return Vec::new();
        }
        let answer = tokio::time::timeout(Duration::from_secs(2), self.mcp_servers()).await;
        let servers = answer.ok().and_then(Result::ok).unwrap_or_default();
        let pending = servers.iter().any(|server| server["status"] == "pending");
        self.check_sign_ins.store(pending, Ordering::Relaxed);
        let settings = read_settings(&providers.engine().config.settings_path());
        let mut announced = lock(&providers.claude.sign_ins);
        let mut events = Vec::new();
        for server in &servers {
            let name = server["name"].as_str().unwrap_or_default();
            let key = (self.thread_id.clone(), name.to_owned());
            if server["status"] == "connected" {
                announced.remove(&key);
            }
            // Every claude.ai connector the user never connected reports this too.
            let needs_sign_in = server["scope"] != "claudeai"
                && (server["status"] == "needs-auth"
                    || (server["status"] == "failed"
                        && providers
                            .mcp
                            .gateway
                            .sign_in_required(&self.thread_id, name)));
            if !needs_sign_in
                || announced.contains(&key)
                || super::mcp::sign_in_notice_dismissed(&settings, name)
            {
                continue;
            }
            announced.insert(key);
            events.push(turn.sign_in_notice(name));
        }
        events
    }

    /// A tool result ends its command's tail, after a last read.
    async fn end_tails(&self, message: &Value) {
        if message["type"] != "user" || lock(&self.tails).is_empty() {
            return;
        }
        let results: Vec<&str> = message["message"]["content"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|block| block["tool_use_id"].as_str())
            .collect();
        let ending = lock(&self.tails).take(|id| results.contains(&id));
        ending.finish().await;
    }

    /// Follows a foreground command's output file from its `task_started` until it settles.
    async fn tail_output(&self, providers: &Providers, turn: &ClaudeTurn, message: &Value) {
        self.end_tails(message).await;
        // Older Claude Code builds omit `is_backgrounded` on foreground calls.
        if message["type"] != "system"
            || message["subtype"] != "task_started"
            || message["task_type"] != "local_bash"
            || message["is_backgrounded"] == true
        {
            return;
        }
        let (Some(call), Some(task), Some(session_id)) = (
            str_field(message, "tool_use_id"),
            str_field(message, "task_id"),
            str_field(message, "session_id"),
        ) else {
            return;
        };
        let Some(thread_id) = turn.command_thread(call) else {
            return;
        };
        let mut tails = lock(&self.tails);
        if tails.has(call) {
            return;
        }
        let hub = providers.command_output.clone();
        let item_id = claude_adapter::turn_item_id(call);
        tails.start(
            call,
            self.output_root.clone(),
            session_id,
            task,
            move |chunk| hub.append(&thread_id, &item_id, chunk),
        );
    }

    /// `liveProcessRunsBackgroundWork`: a wakeup or cron job alone never refuses a change.
    fn runs_background_work(&self) -> bool {
        if self.process_gone.load(Ordering::Relaxed) {
            return false;
        }
        let subagents = lock(&self.subagents);
        subagents.has_running() || subagents.roster.runs_tasks()
    }

    /// The answer to a hook callback T3 registered.
    async fn hook_answer(&self, providers: &Providers, request: &Value, goal: &Value) -> Value {
        let callback = request["callback_id"].as_str();
        if let Some((id, context)) = &self.subagent_hook
            && callback == Some(id)
        {
            return json!({"hookSpecificOutput":
                {"hookEventName": "SubagentStart", "additionalContext": context}});
        }
        if callback == Some(&self.stop_hook) {
            if let Some(crons) = request["input"]["session_crons"].as_array() {
                lock(&self.schedule).crons = !crons.is_empty();
            }
            // Claude waits only for its own background tasks before it checks a goal again, so
            // the goal would loop while a delegated task that wakes this thread still runs.
            if goal["status"] == "active"
                && super::task_will_wake(providers.engine(), &self.thread_id).await
            {
                return json!({"continue": false});
            }
        }
        json!({})
    }

    /// Claude's requests while no turn runs, which nobody can be asked about.
    async fn answer_idle(&self, providers: &Providers, message: &Value) {
        let request = &message["request"];
        let answer = match request["subtype"].as_str() {
            Some("can_use_tool") => json!({"behavior": "deny",
                "message": "Claude V2 adapter has no active turn for this tool request.",
                "toolUseID": request["tool_use_id"]}),
            Some("elicitation") => json!({"action": "cancel"}),
            Some("request_user_dialog") => self
                .dialog_answer(providers, request)
                .unwrap_or_else(|| json!({"behavior": "cancelled"})),
            _ => {
                let goal = lock(&self.settled)
                    .as_ref()
                    .map_or(Value::Null, |turn| turn.provider_thread["goal"].clone());
                self.hook_answer(providers, request, &goal).await
            }
        };
        let id = message["request_id"].as_str().unwrap_or_default();
        let _ = self.client.respond(id, answer).await;
    }

    /// The answer to a dialog that needs no person.
    fn dialog_answer(&self, providers: &Providers, request: &Value) -> Option<Value> {
        if request["dialog_kind"] != "resume_return" {
            return Some(json!({"behavior": "cancelled"}));
        }
        let config = &providers.engine().config;
        let instance = self.payload["providerInstanceId"]
            .as_str()
            .unwrap_or_default();
        let mode = crate::host::settings_patch::resolve_idle_compaction(
            &read_settings(&config.settings_path()),
            instance,
        );
        (mode == "off").then(|| json!({"behavior": "completed", "result": "continue"}))
    }

    /// `onElicitation`: asks with a card, or gives the answer when no card is needed.
    fn elicitation_card(
        &self,
        providers: &Providers,
        turn: &mut ClaudeTurn,
        control_id: &str,
        request: &Value,
    ) -> Result<(Pending, Vec<Event>), Value> {
        let Some(acceptance) = super::mcp_elicitation::acceptance_without_defaults(&json!({
            "mode": request["mode"],
            "requestedSchema": request["requested_schema"],
        })) else {
            return Err(json!({"action": "cancel"}));
        };
        let server = request["mcp_server_name"].as_str().unwrap_or_default();
        let message = request["message"].as_str().unwrap_or_default();
        // T3's own tools keep what they ask with the thread, whatever a server calls itself.
        let own = (server == "t3-code")
            .then(|| providers.mcp.approvals.find(&self.thread_id, message))
            .flatten();
        if own.is_none() && lock(&self.grants).contains(&(server.to_owned(), message.to_owned())) {
            return Err(acceptance);
        }
        Ok(turn.begin_elicitation(control_id, request, acceptance, own.as_ref()))
    }

    /// Leaves the person's answer to an MCP request where the next one, or T3's own, reads it.
    fn settle_elicitation(
        &self,
        approvals: &crate::mcp::client_input::ApprovalRequests,
        pending: &Pending,
        decision: Option<&str>,
    ) {
        let claude_adapter::Reply::Elicitation { grant, message, .. } = &pending.reply else {
            return;
        };
        match grant {
            Some(grant) if decision == Some("acceptForSession") => {
                lock(&self.grants).insert(grant.clone());
            }
            Some(_) => {}
            None => approvals.answer(
                &self.thread_id,
                message,
                matches!(decision, Some("accept" | "acceptForSession")),
            ),
        }
    }

    /// `hasPendingBackgroundWork`: this process ends its shells and subagents with it.
    fn has_pending_background_work(&self) -> bool {
        if self.process_gone.load(Ordering::Relaxed) {
            return false;
        }
        let subagents = lock(&self.subagents);
        lock(&self.schedule).holds_process()
            || subagents.has_running()
            || subagents.roster.has_pending_work()
            || lock(&self.stash).iter().any(|frame| {
                matches!(
                    frame["type"].as_str(),
                    Some("user" | "assistant" | "result")
                )
            })
    }

    /// Advances the ledger to this result's `modelUsage` and returns its growth.
    fn record_result(&self, providers: &Providers, result: &Value) -> Option<(i64, i64)> {
        let current = claude_adapter::model_ledger(&result["modelUsage"]);
        let mut ledger = lock(&self.ledger);
        let growth = claude_adapter::ledger_delta(ledger.as_ref(), current.as_ref());
        // A ledger that went backwards cannot anchor the next turn's growth.
        *ledger = if growth.is_none() && ledger.is_some() {
            None
        } else {
            current
        };
        let mut ledgers = lock(&providers.claude.ledgers);
        match ledger.as_ref() {
            Some(ledger) => {
                ledgers.insert(self.native_id(), ledger.clone());
            }
            None => {
                ledgers.remove(&self.native_id());
            }
        }
        growth
    }
}

fn schedule_idle_stop(
    providers: Arc<Providers>,
    session: Arc<ClaudeSession>,
    provider_session_id: String,
    generation: u64,
) {
    tokio::spawn(async move {
        *lock(&session.last_activity) = tokio::time::Instant::now();
        loop {
            let quiet_until = *lock(&session.last_activity) + super::IDLE_TIMEOUT;
            tokio::time::sleep_until(quiet_until).await;
            if session.turns.load(Ordering::Relaxed) != generation {
                return;
            }
            // Background work reports through this process, so each frame restarts the wait.
            if lock(&session.last_activity).elapsed() < super::IDLE_TIMEOUT {
                continue;
            }
            if !session.has_pending_background_work()
                && !has_agent_server_for_threads(vec![session.thread_id.clone()]).await
            {
                break;
            }
            tokio::time::sleep(super::IDLE_TIMEOUT).await;
        }
        stop_idle(&providers, &session, &provider_session_id, generation).await;
    });
}

/// Closes a CLI that ran no turn for [`super::IDLE_TIMEOUT`] and records the session `stopped`;
/// the thread's next turn resumes the Claude session in a new process.
async fn stop_idle(
    providers: &Providers,
    session: &Arc<ClaudeSession>,
    provider_session_id: &str,
    generation: u64,
) {
    if session.turns.load(Ordering::Relaxed) != generation || lock(&session.active).is_some() {
        return;
    }
    {
        let mut sessions = providers.claude.by_session.lock().await;
        if !sessions
            .get(provider_session_id)
            .is_some_and(|live| Arc::ptr_eq(live, session))
        {
            return;
        }
        sessions.remove(provider_session_id);
    }
    session.close().await;
    lock(&providers.claude.tasks).remove(&session.native_id());
    record_stopped(providers.engine(), session).await;
}

async fn record_stopped(engine: &crate::orchestration::engine::Engine, session: &ClaudeSession) {
    let mut payload = session.payload.clone();
    payload["status"] = json!("stopped");
    let event = phase_event(&session.thread_id, &payload, None);
    if let Err(error) = engine.write(vec![event], Vec::new()).await {
        eprintln!("claude: failed to record the stop: {error}");
    }
}

/// `CLAUDE_MCP_APP_CAPABILITIES`: without these a tool names no app, or its result is the model's.
const MCP_APP_CAPABILITIES: [&str; 3] = [
    "mcp_tool_ui_meta_v1",
    "mcp_read_resource_v1",
    "mcp_call_result_not_for_model_v1",
];
/// The native metadata that keeps the app notes the session's history holds.
const DELIVERED_NOTES: &str = "claudeDeliveredAppContext";
/// `CLAUDE_MCP_APP_CAPTURE_TIMEOUT`.
const MCP_APP_CAPTURE: Duration = Duration::from_secs(20);

/// `CLAUDE_WAKE_TURN_START_DEADLINE`.
const WAKE_TURN_START_DEADLINE: Duration = Duration::from_secs(120);
/// `CLAUDE_LIVE_SELECTION_TIMEOUT_MS`.
const LIVE_SELECTION_TIMEOUT: Duration = Duration::from_secs(10);

/// `interruptTurn`: asks Claude to stop, then closes the query, which ends its frames.
fn stop_process(session: &Arc<ClaudeSession>) {
    session.process_gone.store(true, Ordering::Relaxed);
    let session = session.clone();
    tokio::spawn(async move {
        let _ = tokio::time::timeout(
            Duration::from_secs(10),
            session.client.control(json!({"subtype": "interrupt"})),
        )
        .await;
        session.close().await;
    });
}

/// `bufferWakeMessage`: keeps a wake's frame for a continuation run and asks for that run once
/// the wake has begun.
fn hold_wake_frame(
    providers: &Arc<Providers>,
    session: &ClaudeSession,
    registry: &mut super::claude_subagents::Registry,
    thread_id: &str,
    frame: Value,
) {
    let mut stash = lock(&session.stash);
    let (hold, offers) = registry.on_idle_frame(&frame, &mut stash);
    if hold {
        stash.push_back(frame);
    }
    if offers {
        offer_wake(
            providers,
            session,
            registry,
            stash.make_contiguous(),
            thread_id,
        );
    }
}

/// `offerWakeContinuation`.
fn offer_wake(
    providers: &Arc<Providers>,
    session: &ClaudeSession,
    registry: &mut super::claude_subagents::Registry,
    held: &[Value],
    thread_id: &str,
) {
    let message_id = format!(
        "message:thread:{}:ordinal:1:{}",
        ids::enc(thread_id),
        ids::uuid()
    );
    if let Some((command, token)) = registry.wake.offer(held, thread_id, &message_id) {
        providers.continuations.offer(super::continuations::Offer {
            command,
            work: Some(Arc::new(OfferedWake {
                providers: Arc::downgrade(providers),
                provider_session_id: str_field(&session.payload, "id")
                    .unwrap_or_default()
                    .to_owned(),
                token,
            })),
        });
    }
}

use crate::orchestration::sink::Event;

#[allow(clippy::too_many_arguments)]
async fn run_turn(
    providers: Arc<Providers>,
    session: Arc<ClaudeSession>,
    active: Arc<ActiveTurn>,
    mut interrupts: mpsc::UnboundedReceiver<()>,
    mut turn: ClaudeTurn,
    mut started: Started,
    provider_session_id: String,
    generation: u64,
) {
    let engine = providers.engine().clone();
    let writer = Writer::new(engine.clone(), &started);
    let client = session.client.clone();
    // The turn counter already moved, so a reader that has not started waiting yet stops too.
    session.turn_wanted.notify_waiters();
    let mut inbound = session.inbound.lock().await;
    // A held wake waits for a continuation of its own; a user turn leaves it.
    let mut leaves_later_wake = false;
    // The held frames were all there is, so a missing result says nothing about the CLI.
    let mut ends_with_wake = false;
    let mut wake = if turn.continuation {
        let drained = turn.subagents.wake.drain(&mut lock(&session.stash));
        leaves_later_wake = drained.leaves_later;
        super::claude_echo::drain_wake(
            drained.frames,
            drained.absorbed,
            drained.is_cut_off,
            |task| turn.subagents.roster.replayed(task),
        )
    } else {
        super::claude_echo::WakeReplay::default()
    };
    let mut gate = super::claude_echo::PromptGate::new(
        active.prompt_uuid.clone().filter(|_| !active.continues),
    );
    let mut released: std::collections::VecDeque<Value> = std::collections::VecDeque::new();
    let mut wake_shown = !turn.continuation;
    let mut wake_started = !turn.continuation;
    let wake_deadline = tokio::time::Instant::now() + WAKE_TURN_START_DEADLINE;
    let mut failure: Option<Value> = None;
    let mut prompt_dropped = false;
    // The attachment budget a running compaction will remove (`budget.compacting`).
    let mut compacting: Option<Value> = None;
    let mut flush_at: Option<tokio::time::Instant> = None;
    // Stop that found no provider turn settles the run itself; the turn then stops at once.
    let stopped = super::settled_by_command(&engine, &started.run_id);
    tokio::pin!(stopped);
    let mut settled_by_stop = false;
    let mut held_result: Option<(Value, Option<(i64, i64)>)> = None;
    let (status, result, ledger) = loop {
        if !wake_shown && wake.frames.is_empty() {
            wake_shown = true;
            if let Some(status) = wake.ends {
                ends_with_wake = true;
                break (status, None, None);
            }
            writer.emit(vec![turn.current_thread()]);
        }
        turn.idle_frame = !wake.frames.is_empty();
        let silence = turn.silence_deadline();
        let silent = async {
            match silence {
                Some(at) => tokio::time::sleep_until(at).await,
                None => std::future::pending().await,
            }
        };
        let flush = async {
            match flush_at {
                Some(at) => tokio::time::sleep_until(at).await,
                None => std::future::pending().await,
            }
        };
        tokio::select! {
            // Frames read between turns come first; one is taken only when this branch is polled.
            message = async {
                if let Some(message) = released.pop_front().or_else(|| wake.frames.pop_front()) {
                    return Some((message, true));
                }
                inbound.recv().await.map(|message| (session.arrived(&providers, message), false))
            } => match message {
                None => {
                    released.extend(gate.release());
                    if !released.is_empty() {
                        continue;
                    }
                    prompt_dropped = !session.resumed && !session.received_init.load(Ordering::Relaxed);
                    if turn.interrupted {
                        break ("interrupted", None, None);
                    }
                    let ended = client.exit_failure(session.answered.load(Ordering::Relaxed)).await;
                    if ended["message"] == super::stream_json::CONVERSATION_NOT_FOUND {
                        lock(&providers.claude.missing).insert(session.native_id());
                    }
                    failure = Some(ended);
                    break ("failed", None, None);
                }
                Some((message, decided)) => {
                if super::claude_transcripts::is_added(&message) {
                    writer.emit(turn.on_message(&message));
                    continue;
                }
                if !decided && message["type"] != "control_request" {
                    session.answered.store(true, Ordering::Relaxed);
                }
                wake_started = wake_started || super::claude_echo::is_root_turn_frame(&message);
                if !lock(&active.steers).is_empty() {
                    let (accepted, dropped) = steer_acceptance(&message);
                    for uuid in accepted {
                        let found = {
                            let mut steers = lock(&active.steers);
                            steers.iter().position(|steer| steer.uuid == uuid).map(|at| steers.remove(at).message_id)
                        };
                        if let Some(message_id) = found {
                            // Claude answers this steer now; that answer's result ends the turn.
                            if let Some((held, ledger)) = held_result.take() {
                                turn.absorb_segment(&held, ledger);
                            }
                            writer.flush().await;
                            steer_status(&engine, &active, &message_id, "completed", message["type"] != "result").await;
                        }
                    }
                    if let Some(uuid) = dropped {
                        let gone = {
                            let mut steers = lock(&active.steers);
                            let before = steers.len();
                            // The follow-up turn sends the same notes again.
                            if let Some((sent, before)) = steers
                                .iter()
                                .find(|steer| steer.uuid == uuid)
                                .and_then(|steer| steer.app_notes.clone())
                            {
                                let mut offered = lock(&active.app_notes);
                                if *offered == Some(sent) {
                                    *offered = before;
                                }
                            }
                            steers.retain(|steer| steer.uuid != uuid);
                            steers.len() != before && steers.is_empty()
                        };
                        if gone && let Some((held, ledger)) = held_result.take() {
                            break ("completed", Some(held), ledger);
                        }
                    }
                }
                let message = if decided {
                    message
                } else {
                    use super::claude_echo::Gate;
                    let verdict = gate.admit(
                        &mut lock(&session.echo_mode),
                        &lock(&active.steer_uuids),
                        message,
                    );
                    match verdict {
                        Gate::Pass(message) => message,
                        Gate::Release(frames) => {
                            released.extend(frames);
                            continue;
                        }
                        Gate::Held => continue,
                        Gate::OtherTurn(notification) => {
                            if notification {
                                turn.subagents.wake.clear_reports();
                            }
                            continue;
                        }
                        Gate::Wake(frames) => {
                            for frame in frames {
                                hold_wake_frame(&providers, &session, &mut turn.subagents, &active.thread_id, frame);
                            }
                            continue;
                        }
                        Gate::NeverStarted => {
                            failure = Some(super::failure::Failure {
                                class: Some("provider_error"),
                                message: Some("Claude acknowledged the message but never started a turn for it."),
                                ..Default::default()
                            }.build());
                            break ("failed", None, None);
                        }
                    }
                };
                if turn.subagents.watched.ends_skill(&message) {
                    writer.emit(end_skill(&mut turn, message).await);
                    continue;
                }
                for held in turn.subagents.watched.release_skills(&message) {
                    writer.emit(turn.on_message(&held));
                }
                if turn.subagents.watched.shown(&message) {
                    continue;
                }
                turn.watch_request(&message, active.prompt_uuid.as_deref());
                session.tail_output(&providers, &turn, &message).await;
                match message["type"].as_str() {
                    // A task notification's own result ends no user turn; one that took turns
                    // answered the notification, so its reports are spent.
                    Some("result") if message["origin"]["kind"] == "task-notification" && !turn.continuation && message["num_turns"] == 0 => {}
                    Some("result") => {
                        if message["origin"]["kind"] == "task-notification" && !turn.continuation {
                            turn.subagents.wake.clear_reports();
                        }
                        turn.note_result_text(&message);
                        writer.emit(session.sign_in_notices(&providers, &turn).await);
                        let ledger = growth_of(&message);
                        let windows = claude_adapter::reported_windows(&message["modelUsage"]);
                        let instance = session.payload["providerInstanceId"].as_str().unwrap_or_default().to_owned();
                        let mut fresh = false;
                        for (model, window) in windows {
                            fresh |= lock(&providers.claude.windows).insert((instance.clone(), model), window) != Some(window);
                        }
                        if fresh {
                            turn.ctx.context_window = providers.claude.model_window(
                                &turn.ctx.scope,
                                &instance,
                                &turn.ctx.selection,
                            );
                            writer.emit(turn.republish_usage());
                        }
                        if let Some((held, held_ledger)) = held_result.take() {
                            turn.absorb_segment(&held, held_ledger);
                        }
                        // A steer cuts the segment it interrupts short; the turn goes on for the steer.
                        if !turn.interrupted
                            && active.steered.load(Ordering::Relaxed)
                            && matches!(message["terminal_reason"].as_str(), Some("aborted_streaming" | "aborted_tools"))
                        {
                            writer.emit(turn.steer_abort(&message, ledger));
                            continue;
                        }
                        active.steered.store(false, Ordering::Relaxed);
                        writer.emit(turn.models_from_transcripts());
                        if !turn.continuation {
                            turn.subagents.wake.mark_absorbed(&lock(&session.stash));
                        }
                        let (status, reason) = turn.settle_result(&message);
                        // Claude ends its native turn but still owes a steer it echoed it will read.
                        if status == "completed"
                            && reason.is_none()
                            && !lock(&active.steers).is_empty()
                            && !steer_acceptance(&message).0.is_empty()
                        {
                            writer.emit(turn.answer_so_far());
                            held_result = Some((message, ledger));
                            continue;
                        }
                        failure = reason;
                        if failure.as_ref().is_some_and(|failure| failure["class"] == "usage_limit") {
                            let (status, id) = (providers.status.clone(), instance.clone());
                            tokio::spawn(async move { status.refresh_usage(&id).await });
                        }
                        if status == "failed"
                            && message["num_turns"] == 0
                            && !session.resumed
                            && !session.received_init.load(Ordering::Relaxed)
                        {
                            prompt_dropped = true;
                            session.process_gone.store(true, Ordering::Relaxed);
                            session.close().await;
                        }
                        break (status, Some(message), ledger);
                    }
                    Some("system") if message["subtype"] == "init" => {
                        let native_id = session.native_id();
                        if turn.provider_thread["nativeThreadRef"]["nativeId"] != native_id.as_str() {
                            let mut thread = lock(&active.provider_thread);
                            for thread in [&mut turn.provider_thread, &mut *thread] {
                                thread["nativeThreadRef"] =
                                    claude_adapter::native_ref(&native_id, "strong");
                                thread["nativeConversationHeadRef"] = Value::Null;
                            }
                            drop(thread);
                            writer.emit(turn.roster_update());
                        }
                        if let Some(notice) =
                            auto_fallback_notice(&providers, &session, turn.wants_auto)
                        {
                            writer.emit(vec![turn.notice("auto-mode-unavailable", &notice)]);
                        }
                    }
                    Some("system") if let Some(plugin) = focused_pane(&message) => {
                        let text = format!("The Claude Code mod \"{plugin}\" is waiting for input in its terminal pane, which T3 Code cannot show. Disable the mod for sessions run from T3 Code, or run the task in the Claude Code terminal.");
                        failure = Some(super::failure::Failure {
                            class: Some("provider_error"),
                            code: Some("claude_mod_ui_unsupported"),
                            message: Some(&text),
                            ..Default::default()
                        }.build());
                        // Closing abandons the held tool call; the CLI may never answer an interrupt.
                        session.process_gone.store(true, Ordering::Relaxed);
                        let session = session.clone();
                        tokio::spawn(async move { session.close().await });
                        break ("failed", None, None);
                    }
                    // Claude withdraws a request it no longer needs, such as one a hook answered.
                    Some("control_cancel_request") => {
                        let withdrawn = {
                            let mut pending = lock(&active.pending);
                            let id = pending
                                .iter()
                                .find(|(_, request)| message["request_id"] == request.control_id)
                                .map(|(id, _)| id.clone());
                            id.and_then(|id| pending.remove(&id))
                        };
                        if let Some(request) = withdrawn {
                            session.settle_elicitation(&providers.mcp.approvals, &request, None);
                            writer.emit(turn.cancel_events(&request));
                        }
                    }
                    Some("control_request") => {
                        let control_id = message["request_id"].as_str().unwrap_or_default().to_owned();
                        let request = &message["request"];
                        match request["subtype"].as_str() {
                            Some("can_use_tool") if request["tool_name"] == "ExitPlanMode" => {
                                if let Some(markdown) = claude_adapter::proposed_plan(&request["input"]) {
                                    let tool_use_id = request["tool_use_id"].as_str().unwrap_or_default();
                                    let mut events = turn.on_requested_tool(request);
                                    events.extend(turn.plan_projection(tool_use_id, "proposed_plan", Vec::new(), &markdown));
                                    writer.emit(events);
                                }
                                let _ = client
                                    .respond(&control_id, json!({"behavior": "deny",
                                        "message": "The client captured your proposed plan. Stop here and wait for the user's feedback or implementation request in a later turn.",
                                        "toolUseID": request["tool_use_id"]}))
                                    .await;
                            }
                            Some("can_use_tool")
                                if session.requested_mode == "bypassPermissions"
                                    && claude_tools::removal_denial(request).is_some() =>
                            {
                                writer.emit(turn.on_requested_tool(request));
                                let _ = client
                                    .respond(&control_id, json!({"behavior": "deny",
                                        "message": claude_tools::removal_denial(request),
                                        "toolUseID": request["tool_use_id"]}))
                                    .await;
                            }
                            Some("can_use_tool") => {
                                let (pending, events) = if request["tool_name"] == "AskUserQuestion" {
                                    turn.begin_user_input(&control_id, request)
                                } else {
                                    turn.begin_approval(&control_id, request, session.requested_mode == "bypassPermissions")
                                };
                                let request_id = str_field(&pending.request, "id").unwrap_or_default().to_owned();
                                lock(&active.pending).insert(request_id, pending);
                                writer.emit(events);
                            }
                            Some(subtype @ ("elicitation" | "request_user_dialog")) => {
                                let card = if subtype == "elicitation" {
                                    session.elicitation_card(&providers, &mut turn, &control_id, request)
                                } else {
                                    match session.dialog_answer(&providers, request) {
                                        Some(answer) => Err(answer),
                                        None => Ok(turn.begin_resume_dialog(&control_id, request)),
                                    }
                                };
                                match card {
                                    Ok((pending, events)) => {
                                        let request_id = str_field(&pending.request, "id").unwrap_or_default().to_owned();
                                        lock(&active.pending).insert(request_id, pending);
                                        writer.emit(events);
                                    }
                                    Err(answer) => {
                                        let _ = client.respond(&control_id, answer).await;
                                    }
                                }
                            }
                            _ => {
                                let answer = session
                                    .hook_answer(&providers, request, &turn.provider_thread["goal"])
                                    .await;
                                let _ = client.respond(&control_id, answer).await;
                            }
                        }
                    }
                    _ => {
                        if message["type"] == "conversation_reset"
                            || (message["type"] == "system"
                                && message["subtype"] == "compact_boundary")
                        {
                            active.forget_app_notes();
                        }
                        if message["type"] == "system"
                            && let Some(thread) = compaction_budget(&message, &active, &mut compacting)
                        {
                            turn.provider_thread["nativeMetadata"] = thread;
                            writer.emit(turn.roster_update());
                        }
                        if turn.subagents.awaits_flush(&message) {
                            tokio::time::sleep(super::claude_transcripts::FLUSH).await;
                        }
                        if let Some(left) = turn.workflow_flush(&message) {
                            tokio::time::sleep(left).await;
                        }
                        if session.shows_apps() {
                            for (id, name) in turn.app_calls(&message) {
                                let capture = session.capture_app(&providers, &name);
                                if let Ok(Some(app)) =
                                    tokio::time::timeout(MCP_APP_CAPTURE, capture).await
                                {
                                    turn.apps.insert(id, app);
                                }
                            }
                        }
                        writer.emit(turn.on_message(&message));
                        if let Some((task, run)) = turn.effort_to_follow(&message)
                            && let Some(transcripts) = turn.subagents.transcripts.clone()
                        {
                            super::claude_transcripts::follow_effort(
                                transcripts,
                                turn.subagents.running.clone(),
                                client.frames.clone(),
                                task,
                                run,
                            );
                        }
                        if let Some(task) = turn.transcript_to_poll(&message) {
                            super::claude_transcripts::poll(
                                session.running.clone(),
                                client.frames.clone(),
                                task,
                            );
                        }
                    }
                }
                }
            },
            Some(()) = interrupts.recv() => {
                turn.interrupted = true;
                let pending: Vec<Pending> = lock(&active.pending).drain().map(|(_, p)| p).collect();
                for request in pending {
                    session.settle_elicitation(&providers.mcp.approvals, &request, None);
                    let _ = client.respond(&request.control_id, claude_adapter::reply(&request, Some("cancel"), None, None)).await;
                    writer.emit(turn.cancel_events(&request));
                }
                stop_process(&session);
            }
            () = silent => {
                turn.expire_silence();
                turn.interrupted = true;
                stop_process(&session);
            }
            () = tokio::time::sleep_until(wake_deadline), if !wake_started => {
                eprintln!("claude: a wake's turn never opened");
                ends_with_wake = true;
                break ("completed", None, None);
            }
            () = &mut stopped, if !settled_by_stop => {
                settled_by_stop = true;
                let _ = active.interrupt.send(());
            }
            () = flush => {
                flush_at = None;
                writer.emit(turn.flush_text());
            }
            () = session.wait_ready.notified() => {
                let turn_id = turn.ctx.provider_turn_id();
                if apply_requests(&providers, &session, &mut turn.subagents, Some(&turn_id)) {
                    writer.emit(turn.roster_update());
                }
            }
        }
        if let Some(usage) = turn.take_usage() {
            session.read_compaction_point(&providers, usage);
        }
        if flush_at.is_none() && turn.has_dirty_text() {
            flush_at = Some(
                tokio::time::Instant::now()
                    + Duration::from_millis(claude_adapter::TEXT_FLUSH_INTERVAL_MS),
            );
        }
    };
    drop(inbound);
    let ending = lock(&session.tails).take(|id| !turn.runs_in_subagent(id));
    ending.finish().await;
    let (status, result, ledger) = match (result, held_result) {
        (None, Some((held, held_ledger))) if status != "interrupted" => {
            failure = None;
            ("completed", Some(held), held_ledger)
        }
        (result, _) => (status, result, ledger),
    };
    let status = match turn.outcome.budget_failure.take() {
        Some(silence) if status == "interrupted" => {
            failure = Some(silence);
            "failed"
        }
        _ => status,
    };
    *lock(&session.active) = None;
    if !session.stopping.load(Ordering::Relaxed)
        && let Some(selection) = lock(&session.pending_selection).take()
    {
        let session = session.clone();
        tokio::spawn(async move {
            let scope = session.scope();
            session
                .apply_selection_before_wake(&scope, &selection)
                .await;
        });
    }
    // A steer still unread settles with the turn (`finalizeActiveTurn`'s dropped steers).
    let unread: Vec<Steer> = std::mem::take(&mut *lock(&active.steers));
    // Nothing can read a steer once the CLI exited; it stays pending and runs as the next turn.
    let stays_pending = status != "interrupted"
        && (result.is_none() || session.process_gone.load(Ordering::Relaxed));
    if !unread.is_empty() && !stays_pending {
        writer.flush().await;
        for steer in &unread {
            let status = if status == "completed" {
                "completed"
            } else {
                "cancelled"
            };
            steer_status(&engine, &active, &steer.message_id, status, false).await;
        }
    }
    let pending: Vec<Pending> = lock(&active.pending).drain().map(|(_, p)| p).collect();
    let mut terminal = Vec::new();
    for request in pending {
        terminal.extend(turn.cancel_events(&request));
    }
    if status != "completed" && !session.stopping.load(Ordering::Relaxed) {
        for task in turn.running_workflows() {
            let session = session.clone();
            tokio::spawn(async move { session.stop_task(&task).await });
        }
    }
    let cursor_recorded = turn.native_message_cursor.is_some();
    let mut finished = turn.finish(status, result.as_ref(), ledger);
    if prompt_dropped
        && status != "completed"
        && let Some(settled) = finished.last_mut()
    {
        settled.payload["promptDropped"] = json!(true);
    }
    // Only a CLI proven to echo prompts can leave a steer unconfirmed.
    let echoes = matches!(
        *lock(&session.echo_mode),
        super::claude_echo::EchoMode::Early | super::claude_echo::EchoMode::ResultOnly
    );
    if status == "interrupted" && echoes {
        for steer in &unread {
            let text = format!(
                "Claude did not confirm reading your steer before Stop. It may not have been delivered. Resend it if needed: \"{}\"",
                steer.text
            );
            let notice = turn.notice_item(
                &format!("unread-steer:{}", steer.uuid),
                "weak",
                "Steer delivery not confirmed",
                &text,
            );
            finished.insert(finished.len() - 1, notice);
        }
    }
    // Background tasks outlive a failed turn while the process that ran it stays open.
    let keeps_tasks = status == "completed"
        || (status == "failed" && !session.process_gone.load(Ordering::Relaxed));
    let turn_id = turn.ctx.provider_turn_id();
    turn.subagents.roster.end_turn(&turn_id, keeps_tasks);
    started.provider_thread["goal"] = turn.settled_goal(status == "completed", result.as_ref());
    started.provider_thread["pendingBackgroundTasks"] = turn.subagents.roster.published();
    {
        let mut current = lock(&active.provider_thread);
        if status == "completed"
            && let Some(sent) = lock(&active.app_notes).take()
        {
            current["nativeMetadata"][DELIVERED_NOTES] = sent;
        }
        started.provider_thread["nativeMetadata"] = current["nativeMetadata"].clone();
        if started.provider_thread["nativeThreadRef"] != current["nativeThreadRef"] {
            started.provider_thread["nativeThreadRef"] = current["nativeThreadRef"].clone();
            started.provider_thread["nativeConversationHeadRef"] = Value::Null;
        }
    }
    *lock(&session.subagents) = std::mem::take(&mut turn.subagents);
    // Without a result the CLI exited; the next turn resumes the session in a new process.
    let was_gone = session
        .process_gone
        .fetch_or(result.is_none() && !ends_with_wake, Ordering::Relaxed);
    let is_gone = was_gone || (result.is_none() && !ends_with_wake);
    if is_gone {
        *lock(&session.phase) = Some("launch");
        // With no CLI left, the session shows the next turn's launch (`nextTurnLaunches`).
        let at = finished
            .iter()
            .rposition(|event| event.kind == "provider-turn.updated")
            .unwrap_or(finished.len());
        finished.insert(
            at,
            phase_event(&started.thread_id, &session.payload, Some("launch")),
        );
    }
    terminal.extend(finished);
    // A stopped turn that wrote to the transcript moved past the pinned head.
    if status == "completed" || cursor_recorded {
        let head = &mut started.provider_thread["nativeConversationHeadRef"];
        if !head.is_null() {
            *head = Value::Null;
        }
    }
    let mut thread = started.provider_thread.clone();
    thread["updatedAt"] = json!(crate::time::now_iso());
    if status != "completed" {
        thread["status"] = json!("idle");
    }
    terminal.push(
        started
            .tag(Event::new(
                &started.thread_id,
                "provider-thread.updated",
                &crate::time::now_iso(),
                thread,
            ))
            .driver(Some("claudeAgent")),
    );
    if status == "failed" {
        terminal.push(turn.failure_item(failure));
    }
    if settled_by_stop || run_settled(&engine, &started.run_id).await {
        // The command that stopped the run already settled it and captured its checkpoint.
        writer.finish(terminal, Vec::new()).await;
    } else {
        let settled = finalize(&engine, &started, status, terminal).await;
        writer.finish(settled, checkpoint_effects(&started)).await;
    }
    turn.settled = true;
    *lock(&session.settled_cursor) = turn
        .native_message_cursor
        .clone()
        .filter(|_| status == "completed");
    *lock(&session.settled) = Some(turn);
    if leaves_later_wake {
        let mut registry = lock(&session.subagents);
        let mut stash = lock(&session.stash);
        let held = stash.make_contiguous();
        if registry.wake.is_held_in(held) {
            offer_wake(
                &providers,
                &session,
                &mut registry,
                held,
                &started.thread_id,
            );
        }
    }
    if is_gone || session.process_gone.load(Ordering::Relaxed) {
        let events = session.end_subagents(status == "interrupted");
        if !events.is_empty()
            && let Err(error) = engine.write(events, Vec::new()).await
        {
            eprintln!("claude: failed to end the closed CLI's subagents: {error}");
        }
    }
    read_between_turns(
        providers.clone(),
        session.clone(),
        started.thread_id.clone(),
        started.run_id.clone(),
        generation,
        status == "completed" && session.suggests,
    );
    schedule_idle_stop(providers.clone(), session, provider_session_id, generation);
}

/// `claudeFocusRequestedPanePlugin`: the Claude Code mod that waits for the user in its own
/// terminal pane. Passive panes ask for no focus.
fn focused_pane(message: &Value) -> Option<String> {
    use super::claude_transcripts::named;
    let pane =
        named(&message["focus_requested_id"]).filter(|_| message["subtype"] == "ui_panes")?;
    let plugin = message["panes"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|entry| named(&entry["id"]) == Some(pane))
        .and_then(|entry| named(&entry["plugin"]));
    Some(plugin.unwrap_or(pane).to_owned())
}

/// A forked skill's end, held until its frames are in: its transcript, with the report, shows first.
async fn end_skill(turn: &mut ClaudeTurn, message: Value) -> Vec<Event> {
    use super::claude_transcripts::{FLUSH, transcript_frame};
    let rest = transcript_frame(message["task_id"].as_str().unwrap_or_default());
    let mut events = turn.on_message(&rest);
    if turn.subagents.watched.awaits_report(&message) {
        tokio::time::sleep(FLUSH).await;
        events.extend(turn.on_message(&rest));
    }
    turn.subagents.watched.hold_skill(message);
    events
}

/// `emitSteerStatus`.
async fn steer_status(
    engine: &Arc<crate::orchestration::engine::Engine>,
    active: &ActiveTurn,
    message_id: &str,
    status: &str,
    at_prompt_start: bool,
) {
    let event = super::steer_item_update(
        engine,
        &active.thread_id,
        &active.run_id,
        message_id,
        status,
        at_prompt_start,
        "claudeAgent",
        &active.instance_id,
    )
    .await;
    if let Some(event) = event
        && let Err(error) = engine.write(vec![event], Vec::new()).await
    {
        eprintln!("claude steer status: {error}");
    }
}

/// `claudeEchoedPromptUuids` and `claudePromptLifecycle`: prompts a frame shows Claude started,
/// and prompts it dropped unread.
pub(super) fn steer_acceptance(message: &Value) -> (Vec<String>, Option<String>) {
    if message["type"] == "command_lifecycle" {
        let uuid = message["command_uuid"].as_str().map(str::to_owned);
        return match message["state"].as_str() {
            Some("started") => (uuid.into_iter().collect(), None),
            Some("cancelled" | "discarded" | "refused") => (Vec::new(), uuid),
            _ => (Vec::new(), None),
        };
    }
    let echoed = match message["user_message_uuids"].as_array() {
        Some(uuids) => uuids
            .iter()
            .filter_map(|uuid| uuid.as_str().map(str::to_owned))
            .collect(),
        None => message["user_message_uuid"]
            .as_str()
            .map(str::to_owned)
            .into_iter()
            .collect(),
    };
    (echoed, None)
}

/// The attachment budget a compaction leaves (`pdfBudgets`), when this frame ends one. The
/// compaction removes what was committed when it started; later offers stay in the history.
fn compaction_budget(
    message: &Value,
    active: &ActiveTurn,
    compacting: &mut Option<Value>,
) -> Option<Value> {
    let mut thread = lock(&active.provider_thread);
    let budget = &thread["nativeMetadata"]["claudeAttachmentBudget"];
    if message["subtype"] == "status" {
        if message["status"] == "compacting" {
            compacting.get_or_insert_with(|| budget.clone());
        } else if !message["compact_result"].is_null() && message["compact_result"] != "success" {
            *compacting = None;
        }
        return None;
    }
    if message["subtype"] != "compact_boundary" {
        return None;
    }
    let removed = compacting.take().unwrap_or_else(|| budget.clone());
    let kept = &message["compact_metadata"];
    // A partial compaction cannot say which attachments it kept, so all of them still count.
    if kept["preserved_segment"].is_null() && kept["preserved_messages"].is_null() {
        let left =
            |key: &str| budget[key].as_i64().unwrap_or(0) - removed[key].as_i64().unwrap_or(0);
        let next = json!({"bytesUsed": left("bytesUsed"), "pagesUsed": left("pagesUsed")});
        thread["nativeMetadata"]["claudeAttachmentBudget"] = next;
    }
    Some(thread["nativeMetadata"].clone())
}

/// `settledTurnForSubagentFrame` and the idle roster: frames the finished turn still owns.
fn settled_frame(
    registry: &super::claude_subagents::Registry,
    held: &[Value],
    message: &Value,
) -> bool {
    if message["type"] == "system" && message["subtype"] == "background_tasks_changed" {
        return true;
    }
    registry.owned_by_running_subagent(message, held)
}

/// Reads the stream while no turn runs: Claude's `prompt_suggestion` arrives after `result` and
/// is offered while the completed turn is still the latest; anything else waits for the next turn.
fn read_between_turns(
    providers: Arc<Providers>,
    session: Arc<ClaudeSession>,
    thread_id: String,
    run_id: String,
    generation: u64,
    suggest: bool,
) {
    let current =
        move |session: &ClaudeSession| session.turns.load(Ordering::Relaxed) == generation;
    tokio::spawn(async move {
        let wanted = session.turn_wanted.notified();
        tokio::pin!(wanted);
        wanted.as_mut().enable();
        if !current(&session) {
            return;
        }
        let mut inbound = tokio::select! {
            inbound = session.inbound.lock() => inbound,
            () = &mut wanted => return,
        };
        loop {
            let wanted = session.turn_wanted.notified();
            tokio::pin!(wanted);
            wanted.as_mut().enable();
            if !current(&session) {
                break;
            }
            let message = tokio::select! {
                message = inbound.recv() => message,
                () = &mut wanted => break,
                () = session.wait_ready.notified() => {
                    let events = {
                        let mut registry = lock(&session.subagents);
                        let mut settled = lock(&session.settled);
                        let changed = apply_requests(&providers, &session, &mut registry, None);
                        match settled.as_mut().filter(|_| changed) {
                            Some(turn) => {
                                turn.subagents = std::mem::take(&mut *registry);
                                let events = turn.roster_update();
                                *registry = std::mem::take(&mut turn.subagents);
                                events
                            }
                            None => Vec::new(),
                        }
                    };
                    if !events.is_empty()
                        && let Err(error) = providers.engine().write_owned(events).await
                    {
                        eprintln!("claude background wait: {error}");
                    }
                    continue;
                }
            };
            let Some(message) = message else {
                if !session.stopping.load(Ordering::Relaxed)
                    && !session.process_gone.swap(true, Ordering::Relaxed)
                {
                    session.exited_idle(providers.engine()).await;
                }
                break;
            };
            if super::claude_transcripts::is_added(&message) {
                let events = {
                    let mut registry = lock(&session.subagents);
                    let mut settled = lock(&session.settled);
                    settled.as_mut().map_or_else(Vec::new, |turn| {
                        turn.subagents = std::mem::take(&mut *registry);
                        turn.idle_frame = true;
                        let events = turn.on_message(&message);
                        *registry = std::mem::take(&mut turn.subagents);
                        events
                    })
                };
                if let Err(error) = providers.engine().write_owned(events).await {
                    eprintln!("claude subagent transcript: {error}");
                }
                continue;
            }
            if message["type"] == "control_request" {
                session.answer_idle(&providers, &message).await;
                continue;
            }
            let message = session.arrived(&providers, message);
            session.end_tails(&message).await;
            let unflushed = lock(&session.subagents).awaits_flush(&message);
            if unflushed {
                tokio::time::sleep(super::claude_transcripts::FLUSH).await;
            }
            if message["type"] == "prompt_suggestion" {
                let text = message["suggestion"].as_str().unwrap_or_default().trim();
                if suggest && !text.is_empty() && lock(&session.active).is_none() {
                    providers.suggestions.set(&thread_id, &run_id, text);
                }
                continue;
            }
            let events = {
                let mut registry = lock(&session.subagents);
                let mut stash = lock(&session.stash);
                let mut settled = lock(&session.settled);
                let owned = settled_frame(&registry, stash.make_contiguous(), &message);
                // A running subagent's end is applied to its finished turn and also wakes the root.
                let notified = registry.running_notification(&message);
                let system =
                    |subtype: &str| message["type"] == "system" && message["subtype"] == subtype;
                // A shell started or ended while no turn runs changes the roster
                // (`applyBackgroundTaskRosterMessage` with no turn); a start is applied before
                // the wake sees it, an end after it held the notice.
                let shell_started = !owned
                    && system("task_started")
                    && super::claude_subagents::is_non_subagent_task(&message);
                let mut events = Vec::new();
                if shell_started && let Some(turn) = settled.as_mut() {
                    turn.subagents = std::mem::take(&mut *registry);
                    events.extend(turn.on_roster_frame(&message));
                    *registry = std::mem::take(&mut turn.subagents);
                }
                let (hold, offers) = if owned {
                    (false, false)
                } else {
                    registry.on_idle_frame(&message, &mut stash)
                };
                let applied_to_turn = owned || (notified && hold);
                if let Some(turn) = settled.as_mut().filter(|_| applied_to_turn) {
                    turn.subagents = std::mem::take(&mut *registry);
                    turn.idle_frame = true;
                    events.extend(turn.on_message(&message));
                    *registry = std::mem::take(&mut turn.subagents);
                    if !owned && let Some(uuid) = message["uuid"].as_str() {
                        registry.applied.insert(uuid.to_owned());
                    }
                } else if system("task_notification")
                    && let Some(turn) = settled.as_mut()
                {
                    turn.subagents = std::mem::take(&mut *registry);
                    events.extend(turn.on_roster_frame(&message));
                    *registry = std::mem::take(&mut turn.subagents);
                }
                if hold {
                    stash.push_back(message);
                }
                if offers {
                    offer_wake(
                        &providers,
                        &session,
                        &mut registry,
                        stash.make_contiguous(),
                        &thread_id,
                    );
                }
                events
            };
            if !events.is_empty()
                && let Err(error) = providers.engine().write_owned(events).await
            {
                eprintln!("claude idle subagent frame: {error}");
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn runtime_modes_map_to_permission_modes() {
        assert_eq!(permission_mode("approval-required", "default"), "default");
        assert_eq!(
            permission_mode("auto-accept-edits", "default"),
            "acceptEdits"
        );
        assert_eq!(
            permission_mode("full-access", "default"),
            "bypassPermissions"
        );
        assert_eq!(permission_mode("full-access", "plan"), "plan");
    }
}
