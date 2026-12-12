//! Claude sessions over the Claude Code CLI in stream-json mode, driven the way the Claude Agent
//! SDK drives it for the TS adapter (`makeClaudeQueryOptions` → the SDK's argv, `initialize`
//! control request, user messages on stdin, `can_use_tool` / `hook_callback` answers,
//! `interrupt`, `set_model`). One CLI process per thread, resumed by session id after it exits.
//! The CLI is the user's own install and login; this server never reads its credentials.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{Map, Value, json};
use tokio::sync::mpsc;

use super::claude_adapter::{self, ClaudeContext, ClaudeTurn, Pending};
use super::stream_json::StreamJsonClient;
use super::{
    ProviderError, Providers, RunStartContext, Started, Writer, begin_run, checkpoint_effects,
    failed, finalize, instance_config, lock, session_events,
};
use crate::orchestration::{ids, str_field};

/// `ClaudeProviderCapabilitiesV2`, reduced to what this port implements: no fork, rollback,
/// steering, background work or subagent handling yet.
pub fn capabilities() -> Value {
    json!({
        "sessions": {"supportsMultipleProviderThreadsPerSession": false, "supportsModelSwitchInSession": true,
            "supportsProviderSwitchingViaHandoff": true, "supportsRuntimeModeSwitchInSession": false,
            "pendingRequestsSurviveRestart": false},
        "threads": {"canCreateEmptyThread": true, "canReadThreadSnapshot": false, "canRollbackThread": false,
            "canForkThread": false, "canForkFromTurn": false, "canForkWhileSourceRunning": false,
            "canForkFromSubagentThread": false, "exposesNativeThreadId": true},
        "turns": {"exposesNativeTurnId": false, "emitsTurnStarted": true, "emitsTurnCompleted": true,
            "supportsInterrupt": true, "supportsNativeResume": true, "supportsActiveSteering": false,
            "activeSteeringInterruptsTools": false, "activeSteeringDuringCompaction": false,
            "supportsSteeringByInterruptRestart": false, "supportsQueuedMessages": true,
            "terminalStatusQuality": "strong"},
        "streaming": {"streamsAssistantText": true, "streamsReasoning": true, "streamsToolOutput": false,
            "streamsPlanText": false, "emitsMessageCompleted": true},
        "tools": {"exposesToolItemIds": true, "emitsToolStarted": true, "emitsToolCompleted": true,
            "emitsToolOutput": true, "supportsMcpTools": true, "supportsDynamicToolCallbacks": false,
            "supportsBackgroundWait": false},
        "approvals": {"supportsCommandApproval": true, "supportsFileReadApproval": true,
            "supportsFileChangeApproval": true, "supportsApplyPatchApproval": false,
            "approvalsHaveNativeRequestIds": true, "approvalCallbacksAreLiveOnly": true,
            "approvalsCanOriginateFromSubagents": false},
        "planning": {"emitsPlanUpdated": false, "emitsTodoList": false, "emitsProposedPlan": false,
            "supportsStructuredQuestions": false, "planDeltasHaveItemIds": false},
        "subagents": {"supportsSubagents": false, "exposesSubagentThreadIds": false,
            "emitsSubagentLifecycle": false, "canWaitForSubagents": false, "canCloseSubagents": false,
            "canForkSubagentThread": false},
        "context": {"acceptsSystemContext": true, "acceptsDeveloperContext": false,
            "acceptsSyntheticUserContext": true, "canGenerateSummaries": true,
            "canConsumeHandoffSummaries": true, "supportsDeltaHandoff": true,
            "supportsFullThreadHandoff": true, "maxRecommendedHandoffChars": null},
        "checkpointing": {"appCanCheckpointFilesystem": true, "supportsNestedCheckpointScopes": true,
            "providerCanRollbackConversation": false, "providerRollbackReturnsSnapshot": false,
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
    pub launch_args: Vec<String>,
}

pub fn launch_base(config: &Value) -> Launch {
    let binary = str_field(config, "binaryPath")
        .filter(|path| !path.trim().is_empty())
        .unwrap_or("claude")
        .to_owned();
    let mut env = Vec::new();
    if let Some(home) = str_field(config, "homePath").filter(|path| !path.trim().is_empty()) {
        env.push((
            "CLAUDE_CONFIG_DIR".to_owned(),
            super::codex::expand_home(home),
        ));
    }
    let launch_args = str_field(config, "launchArgs")
        .unwrap_or_default()
        .split_whitespace()
        .map(str::to_owned)
        .collect();
    Launch {
        binary,
        env,
        launch_args,
    }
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

/// `buildRuntimeInstructions({harness: "Claude Code"})`: the system prompt append.
const RUNTIME_INSTRUCTIONS: &str = "<runtime_info>In case you're asked: you are running in T3 Code through the Claude Code harness. No need to mention this otherwise. You can embed images, video, and audio using Markdown image syntax with absolute file paths. Link every other file you cite or produce by its absolute path, as in [http.ts:42](/abs/path/http.ts:42), so the user can open it in T3 Code's files viewer.</runtime_info>\n\n<pull_request_linking>\nLink each PR you create, take over, or push to: link_pull_request, or link_pull_requests for several, full URL, every stack layer, as your next call. Host tools don't link for you. If linking fails, say so. Skip PRs you only read or review and PRs named only as background. Call watch_pull_request when asked to monitor or babysit, or when work you were asked to do, such as a merge, still waits on checks or reviews, even after an earlier unwatch. Finish any needed branch update and push first, then watch and end your turn. Otherwise act now or hand back. Delegated children never watch, even if the brief says babysit. After PR work, a child's last line is: PR <full URL>, head <SHA>, checks and reviews <state>. Links and watches persist across pushes. For PR waits, no sleep, loops, gh --watch, Monitor or ScheduleWakeup. Before handback, call unwatch_pull_request on any PR you watch. When pull_request_* tools are listed, use them, ci_logs and ci_rerun for PRs and checks, not forge CLIs, unless the user asks. pull_request_create links for you.\nIf available, call link_issue for each issue you take on or file, even via CLI; skip issues you only read.\n</pull_request_linking>";

/// T3 Code's own MCP server for a thread, as the `mcp_set_servers` control request carries it.
///
/// This is where the thread-bound MCP server and its token plug in once the server issues
/// per-session MCP tokens: return `{"t3-code": {"type": "http", "url": "<origin>/mcp",
/// "headers": {"Authorization": "Bearer <token>"}, "timeout": 3900000}}` (what the TS adapter
/// sends) and add `--allowedTools=mcp__t3-code__*` in [`session_args`]. Until then turns run
/// without T3 tools.
fn t3_mcp_servers(_thread_id: &str) -> Option<Value> {
    None
}

/// The default effort of a catalog model (`compileClaudeModelSelection`).
fn default_effort(model: &str) -> Option<String> {
    super::status::claude_catalog_models(None)
        .into_iter()
        .find(|m| m["slug"] == model)
        .and_then(|m| {
            m["capabilities"]["optionDescriptors"]
                .as_array()?
                .iter()
                .find(|d| d["id"] == "effort")?["options"]
                .as_array()?
                .iter()
                .find(|o| o["isDefault"] == true)
                .and_then(|o| o["id"].as_str().map(str::to_owned))
        })
}

fn session_args(
    start: &RunStartContext,
    attachments: &str,
    native_id: &str,
    resume: bool,
) -> Vec<String> {
    let mut args = stream_json_args();
    args.push("--thinking=adaptive".into());
    args.push("--thinking-display=summarized".into());
    let effort = start
        .model_option("effort")
        .and_then(Value::as_str)
        .filter(|effort| !matches!(*effort, "default" | "ultrathink"))
        .map(str::to_owned)
        .or_else(|| default_effort(start.model()));
    if let Some(effort) = effort {
        args.push(format!("--effort={effort}"));
    }
    args.push(format!("--model={}", start.model()));
    args.push("--permission-prompt-tool=stdio".into());
    args.push("--tools=default".into());
    let mode = permission_mode(&start.runtime_mode, &start.interaction_mode);
    args.push(format!("--permission-mode={mode}"));
    if mode == "bypassPermissions" {
        args.push("--allow-dangerously-skip-permissions".into());
    }
    args.push("--include-partial-messages".into());
    args.push(format!("--add-dir={}", start.cwd));
    args.push(format!("--add-dir={attachments}"));
    args.push(if resume {
        format!("--resume={native_id}")
    } else {
        format!("--session-id={native_id}")
    });
    args.extend(["--thinking-display".into(), "summarized".into()]);
    args.extend([
        "--settings".into(),
        r#"{"showThinkingSummaries":true}"#.into(),
    ]);
    args
}

pub struct ClaudeSession {
    client: Arc<StreamJsonClient>,
    native_id: String,
    model: tokio::sync::Mutex<String>,
    payload: Value,
    inbound: tokio::sync::Mutex<super::stream_json::Inbound>,
    active: Mutex<Option<Arc<ActiveTurn>>>,
}

struct ActiveTurn {
    provider_turn_id: String,
    interrupt: mpsc::UnboundedSender<()>,
    pending: Mutex<HashMap<String, Pending>>,
}

#[derive(Default)]
pub struct Sessions {
    by_session: tokio::sync::Mutex<HashMap<String, Arc<ClaudeSession>>>,
}

impl Sessions {
    pub async fn respond(
        &self,
        provider_session_id: &str,
        request_id: &str,
        decision: Option<&str>,
        _answers: Option<&Map<String, Value>>,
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
        session
            .client
            .respond(
                &pending.control_id,
                claude_adapter::permission_result(&pending, decision),
            )
            .await
            .map_err(|error| failed(error.to_string()))?;
        Ok(true)
    }

    pub async fn interrupt(&self, provider_session_id: &str, provider_turn_id: &str) -> bool {
        let Some(session) = self
            .by_session
            .lock()
            .await
            .get(provider_session_id)
            .cloned()
        else {
            return false;
        };
        if let Some(active) = lock(&session.active).clone()
            && active.provider_turn_id == provider_turn_id
        {
            let _ = active.interrupt.send(());
        }
        true
    }

    pub async fn shutdown(&self) {
        let sessions: Vec<Arc<ClaudeSession>> = self
            .by_session
            .lock()
            .await
            .drain()
            .map(|(_, s)| s)
            .collect();
        for session in sessions {
            session.client.close().await;
        }
    }
}

async fn open_session(
    providers: &Arc<Providers>,
    start: &RunStartContext,
    provider_session_id: &str,
) -> Result<(Arc<ClaudeSession>, bool), ProviderError> {
    if let Some(session) = providers
        .claude
        .by_session
        .lock()
        .await
        .get(provider_session_id)
        .cloned()
    {
        return Ok((session, false));
    }
    let instance_id = start.instance_id();
    let base = launch_base(&instance_config(providers.engine(), instance_id));
    let recorded = start.provider_thread["nativeThreadRef"]["nativeId"]
        .as_str()
        .map(str::to_owned);
    let resume = recorded.is_some();
    let native_id = recorded.unwrap_or_else(ids::uuid);
    let attachments = providers.engine().config.state_dir.join("attachments");
    let mut args = session_args(
        start,
        &attachments.display().to_string(),
        &native_id,
        resume,
    );
    args.extend(base.launch_args.iter().cloned());
    let mut env = base.env.clone();
    env.push(("T3CODE_THREAD_ID".into(), start.thread_id.clone()));
    env.push(("CLAUDE_CODE_SDK_READS_SESSION_STATE".into(), "1".into()));
    let (client, inbound) =
        StreamJsonClient::spawn(&base.binary, &args, &PathBuf::from(&start.cwd), &env)
            .map_err(|error| failed(error.to_string()))?;
    let mut initialize = json!({
        "subtype": "initialize",
        "hooks": {"Stop": [{"hookCallbackIds": ["hook_0"]}]},
        "appendSystemPrompt": RUNTIME_INSTRUCTIONS,
    });
    if !start.thread_title.is_empty() {
        initialize["title"] = json!(start.thread_title);
    }
    initialize["promptSuggestions"] = json!(false);
    initialize["supportedDialogKinds"] = json!(["resume_return"]);
    let initialized = tokio::time::timeout(Duration::from_secs(60), client.control(initialize))
        .await
        .map_err(|_| failed("Claude Code did not answer initialize within 60 seconds."))?;
    if let Err(error) = initialized {
        client.kill().await;
        return Err(failed(error.to_string()));
    }
    if let Some(servers) = t3_mcp_servers(&start.thread_id) {
        let _ = client
            .control(json!({"subtype": "mcp_set_servers", "servers": servers}))
            .await;
    }
    let now = crate::time::now_iso();
    let payload = json!({
        "id": provider_session_id,
        "driver": "claudeAgent",
        "providerInstanceId": instance_id,
        "status": "ready",
        "cwd": start.cwd,
        "model": start.model(),
        "capabilities": capabilities(),
        "createdAt": now,
        "updatedAt": now,
        "lastError": null,
    });
    let session = Arc::new(ClaudeSession {
        client,
        native_id,
        model: tokio::sync::Mutex::new(start.model().to_owned()),
        payload,
        inbound: tokio::sync::Mutex::new(inbound),
        active: Mutex::new(None),
    });
    providers
        .claude
        .by_session
        .lock()
        .await
        .insert(provider_session_id.to_owned(), session.clone());
    Ok((session, true))
}

/// The `provider-turn.start` effect for a Claude run.
pub(crate) async fn start_turn(
    providers: &Arc<Providers>,
    start: RunStartContext,
    run_id: &str,
) -> Result<(), ProviderError> {
    let instance_id = start.instance_id().to_owned();
    let provider_session_id = str_field(&start.provider_thread, "providerSessionId")
        .map(str::to_owned)
        .unwrap_or_else(|| super::session_id_for("claudeAgent", &instance_id, &start.thread_id));
    let (session, attached) = open_session(providers, &start, &provider_session_id).await?;
    {
        let mut model = session.model.lock().await;
        if *model != start.model() {
            session
                .client
                .control(json!({"subtype": "set_model", "model": start.model()}))
                .await
                .map_err(|error| failed(error.to_string()))?;
            *model = start.model().to_owned();
        }
    }
    let title = start.thread_title.clone();
    let mut events = session_events(
        &start.thread_id,
        "claudeAgent",
        &instance_id,
        &session.payload,
        attached,
    );
    let (started, begun) = begin_run(
        &start,
        run_id,
        "claudeAgent",
        &provider_session_id,
        &session.native_id,
        |thread| {
            thread["nativeMetadata"] = json!({"title": title});
        },
    );
    events.extend(begun);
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
    };
    let turn = ClaudeTurn::new(ctx);
    events.push(turn.started_event());
    // The prompt's encoded size counts against Claude's attachment budget.
    let budget = serde_json::to_string(&start.text).map_or(0, |text| text.len());
    let mut thread = started.provider_thread.clone();
    thread["nativeMetadata"] = json!({"title": start.thread_title,
        "claudeAttachmentBudget": {"bytesUsed": budget, "pagesUsed": 0}});
    thread["goal"] = Value::Null;
    thread["pendingBackgroundTasks"] = json!([]);
    thread["updatedAt"] = json!(crate::time::now_iso());
    let thread = crate::orchestration::commands::canonical_provider_thread(thread);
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
    providers
        .engine()
        .write(events, Vec::new())
        .await
        .map_err(|error| failed(error.to_string()))?;
    let (interrupt_tx, interrupt_rx) = mpsc::unbounded_channel();
    let active = Arc::new(ActiveTurn {
        provider_turn_id: turn.ctx.provider_turn_id(),
        interrupt: interrupt_tx,
        pending: Mutex::new(HashMap::new()),
    });
    *lock(&session.active) = Some(active.clone());
    session
        .client
        .send(
            &json!({"type": "user", "message": {"role": "user", "content": start.text},
            "parent_tool_use_id": null, "uuid": ids::uuid()}),
        )
        .await
        .map_err(|error| failed(error.to_string()))?;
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
    ));
    Ok(())
}

use crate::orchestration::sink::Event;

async fn run_turn(
    providers: Arc<Providers>,
    session: Arc<ClaudeSession>,
    active: Arc<ActiveTurn>,
    mut interrupts: mpsc::UnboundedReceiver<()>,
    mut turn: ClaudeTurn,
    started: Started,
    provider_session_id: String,
) {
    let engine = providers.engine().clone();
    let writer = Writer::new(engine.clone());
    let client = session.client.clone();
    let mut inbound = session.inbound.lock().await;
    let mut flush_at: Option<tokio::time::Instant> = None;
    let (status, result) = loop {
        let flush = async {
            match flush_at {
                Some(at) => tokio::time::sleep_until(at).await,
                None => std::future::pending().await,
            }
        };
        tokio::select! {
            message = inbound.recv() => match message {
                None => break ("failed", None),
                Some(message) => match message["type"].as_str() {
                    Some("result") => {
                        let status = if turn.interrupted {
                            "interrupted"
                        } else if message["is_error"] == true || message["subtype"] != "success" {
                            "failed"
                        } else {
                            "completed"
                        };
                        break (status, Some(message));
                    }
                    Some("control_request") => {
                        let control_id = message["request_id"].as_str().unwrap_or_default().to_owned();
                        let request = &message["request"];
                        match request["subtype"].as_str() {
                            Some("can_use_tool") => {
                                let (pending, events) = turn.begin_approval(&control_id, request);
                                let request_id = str_field(&pending.request, "id").unwrap_or_default().to_owned();
                                lock(&active.pending).insert(request_id, pending);
                                writer.emit(events);
                            }
                            // The registered Stop hook continues as Claude would on its own.
                            _ => {
                                let _ = client.respond(&control_id, json!({})).await;
                            }
                        }
                    }
                    _ => writer.emit(turn.on_message(&message)),
                },
            },
            Some(()) = interrupts.recv() => {
                turn.interrupted = true;
                let pending: Vec<Pending> = lock(&active.pending).drain().map(|(_, p)| p).collect();
                for request in pending {
                    let _ = client.respond(&request.control_id, claude_adapter::permission_result(&request, Some("cancel"))).await;
                    writer.emit(turn.cancel_events(&request));
                }
                let _ = client.control(json!({"subtype": "interrupt"})).await;
            }
            () = flush => {
                flush_at = None;
                writer.emit(turn.flush_text());
            }
        }
        if flush_at.is_none() && turn.has_dirty_text() {
            flush_at = Some(
                tokio::time::Instant::now()
                    + Duration::from_millis(claude_adapter::TEXT_FLUSH_INTERVAL_MS),
            );
        }
    };
    drop(inbound);
    *lock(&session.active) = None;
    let pending: Vec<Pending> = lock(&active.pending).drain().map(|(_, p)| p).collect();
    let mut terminal = Vec::new();
    for request in pending {
        terminal.extend(turn.cancel_events(&request));
    }
    terminal.extend(turn.finish(status, result.as_ref()));
    let mut thread = started.provider_thread.clone();
    thread["updatedAt"] = json!(crate::time::now_iso());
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
    let settled = finalize(&engine, &started, status, terminal).await;
    writer.finish(settled, checkpoint_effects(&started)).await;
    if result.is_none() {
        // The CLI exited: the next turn resumes the session in a new process.
        providers
            .claude
            .by_session
            .lock()
            .await
            .remove(&provider_session_id);
    }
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
