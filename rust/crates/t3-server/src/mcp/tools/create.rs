//! `create_threads` (`OrchestratorMcpService.createThreads`): a calling thread makes ordinary
//! threads in its project, each started with its prompt if it has one, and each shown on the
//! caller's run as a `thread_created` item.

use serde_json::{Value, json};

use super::access::{self, thread_link};
use super::delegate::{acts_as_caller, latest_active_run, read, read_runs, resolve_target};
use super::modes::{first_line_title, resolve_interaction_mode, resolve_runtime_mode};
use super::threads::uri_component;
use super::{failure, ok};
use crate::SharedState;
use crate::mcp::{Caller, ToolResult};
use crate::orchestration::engine::CommitError;
use crate::orchestration::str_field;
use crate::server_config::{project_instance_enabled, read_providers, read_settings};

/// `stableCommandId` with an index.
fn command_id(caller: &Caller, key: &str, operation: &str, index: usize) -> String {
    format!(
        "command:mcp:{}:{}:{}:{index}",
        uri_component(&caller.request_namespace()),
        uri_component(operation),
        uri_component(key)
    )
}

/// `stableThreadId` / `stableMessageId`.
fn stable_id(prefix: &str, caller: &Caller, key: &str, index: usize) -> String {
    format!(
        "{prefix}:mcp:{}:{}:{index}",
        uri_component(&caller.request_namespace()),
        uri_component(key)
    )
}

/// `threadTitle`: the title, else the prompt's first line, cut to 80 UTF-16 units.
fn thread_title(
    parent_title: &str,
    prompt: Option<&str>,
    title: Option<&str>,
    index: usize,
) -> String {
    let detail = first_line_title(title)
        .filter(|t| !t.is_empty())
        .or_else(|| {
            prompt
                .map(str::trim)
                .and_then(|p| p.split(['\r', '\n', '\u{2028}', '\u{2029}']).next())
                .map(str::trim)
                .filter(|p| !p.is_empty())
                .map(str::to_owned)
        });
    let Some(detail) = detail else {
        return format!("{parent_title} thread {}", index + 1);
    };
    if detail.encode_utf16().count() <= 80 {
        return detail;
    }
    let mut kept = String::new();
    let mut units = 0;
    for c in detail.chars() {
        if units + c.len_utf16() > 77 {
            break;
        }
        units += c.len_utf16();
        kept.push(c);
    }
    format!("{kept}...")
}

fn dispatch_error(error: CommitError) -> String {
    match error {
        CommitError::Refused(refusal) => refusal.0,
        other => other.to_string(),
    }
}

/// `t3_submit_output`: the calling turn hands back the result it was asked for.
pub async fn submit_output(state: &SharedState, caller: &Caller, args: &Value) -> ToolResult {
    let thread = acts_as_caller(state, caller).await?;
    access::read_caller(state, caller).await?;
    match state
        .orchestrator
        .submit_output(
            &thread.thread_id,
            &access::new_command_id(),
            str_field(args, "json").unwrap_or_default(),
        )
        .await
    {
        Ok(run_id) => ok(json!({"runId": run_id})),
        Err(Some(message)) => Err(failure("invalid_request", &message)),
        Err(None) => Err(access::unavailable()),
    }
}

#[allow(clippy::too_many_lines)]
pub async fn create(state: &SharedState, caller: &Caller, args: &Value) -> ToolResult {
    let thread = acts_as_caller(state, caller).await?;
    access::require_orchestration(caller)?;
    let Some(parent) = access::shell(state, &thread.thread_id).await? else {
        return Err(failure(
            "orchestration_error",
            &format!(
                "Unable to read thread {}: thread not found",
                thread.thread_id
            ),
        ));
    };
    let parent_runs = read_runs(state, &thread.thread_id).await?;
    let Some(parent_run) = latest_active_run(&parent_runs).cloned().filter(|run| {
        !run["rootNodeId"].is_null()
            && run["providerInstanceId"] == thread.provider_instance_id.as_str()
    }) else {
        return Err(failure(
            "parent_not_active",
            "Thread creation requires an active run owned by this MCP provider session.",
        ));
    };
    let settings = read_settings(&state.config.settings_path());
    let providers = read_providers(&state.config.caches_dir(), &settings);
    let key = str_field(args, "clientRequestId")
        .map_or_else(|| uuid::Uuid::new_v4().to_string(), str::to_owned);
    let project = str_field(&parent, "projectId")
        .unwrap_or_default()
        .to_owned();
    let mut created = Vec::new();
    for (index, request) in args["threads"].as_array().into_iter().flatten().enumerate() {
        let create_id = command_id(caller, &key, "create-thread", index);
        let thread_id = stable_id("thread", caller, &key, index);
        let receipt = create_id.clone();
        let replay = read(state, move |connection| {
            connection
                .query_row(
                    "SELECT EXISTS (SELECT 1 FROM orchestration_command_receipts WHERE command_id = ?1)",
                    [receipt],
                    |row| row.get::<_, bool>(0),
                )
                .map_err(|e| failure("orchestration_error", &e.to_string()))
        })
        .await?;
        let committed = if replay {
            access::shell(state, &thread_id).await?
        } else {
            None
        };
        let mut target = request.get("target").filter(|t| !t.is_null()).cloned();
        if let Some(committed) = &committed {
            let mut with_instance = target.unwrap_or_else(|| json!({}));
            with_instance["providerInstanceId"] = committed["modelSelection"]["instanceId"].clone();
            target = Some(with_instance);
        }
        let resolved = resolve_target(&settings, &providers, &parent, target.as_ref(), replay)?;
        let instance = str_field(&resolved.model_selection, "instanceId")
            .unwrap_or_default()
            .to_owned();
        let runtime_mode = resolve_runtime_mode(
            str_field(&parent, "runtimeMode").unwrap_or_default(),
            str_field(request, "runtimeMode"),
            Some((&instance, &resolved.supported_runtime_modes)),
        )?;
        let interaction_mode = resolve_interaction_mode(
            str_field(&parent, "interactionMode").unwrap_or_default(),
            str_field(request, "interactionMode"),
        )?;
        if !replay && !project_instance_enabled(&settings, Some(&project), &instance) {
            return Err(failure(
                "invalid_request",
                &format!("Provider instance \"{instance}\" is disabled for project {project}."),
            ));
        }
        let prompt = str_field(request, "prompt");
        let title = thread_title(
            str_field(&parent, "title").unwrap_or_default(),
            prompt,
            str_field(request, "title"),
            index,
        );
        let mut command = json!({
            "type": "thread.create",
            "createdBy": "agent",
            "creationSource": "mcp",
            "commandId": create_id,
            "threadId": thread_id,
            "projectId": project,
            "title": title,
        });
        if str_field(request, "title").is_some_and(|t| !t.trim().is_empty()) {
            command["titleRenamed"] = json!(true);
        }
        command["modelSelection"] = resolved.model_selection;
        command["runtimeMode"] = json!(runtime_mode);
        command["interactionMode"] = json!(interaction_mode);
        command["branch"] = parent["branch"].clone();
        command["worktreePath"] = parent["worktreePath"].clone();
        for key in ["toolOverrides", "linkOrigin"] {
            if let Some(value) = parent.get(key).filter(|v| !v.is_null()) {
                command[key] = value.clone();
            }
        }
        if let Some(prompt) = prompt {
            command["initialMessage"] = json!({
                "senderThreadId": thread.thread_id,
                "messageId": stable_id("message", caller, &key, index),
                "text": prompt,
                "attachments": [],
            });
        }
        if let Err(error) = state.orchestrator.dispatch_json(command).await {
            return Err(failure(
                "orchestration_error",
                &format!(
                    "Unable to create thread {}: {}",
                    index + 1,
                    dispatch_error(error)
                ),
            ));
        }
        let Some(made) = access::shell(state, &thread_id).await? else {
            return Err(access::unavailable());
        };
        let selection = made["modelSelection"].clone();
        let mut runs = read_runs(state, &thread_id).await?;
        // A replayed creation that carried no prompt has no run yet.
        if let Some(prompt) = prompt.filter(|_| runs.is_empty()) {
            let dispatched = state
                .orchestrator
                .dispatch_json(json!({
                    "type": "message.dispatch",
                    "senderThreadId": thread.thread_id,
                    "messageId": stable_id("message", caller, &key, index),
                    "text": prompt,
                    "attachments": [],
                    "createdBy": "agent",
                    "creationSource": "mcp",
                    "commandId": command_id(caller, &key, "dispatch-thread", index),
                    "threadId": thread_id,
                    "modelSelection": selection,
                    "dispatchMode": {"type": "start_immediately"},
                }))
                .await;
            if let Err(error) = dispatched {
                return Err(failure(
                    "orchestration_error",
                    &format!(
                        "Unable to start thread {}: {}",
                        index + 1,
                        dispatch_error(error)
                    ),
                ));
            }
            runs = read_runs(state, &thread_id).await?;
        }
        let run = runs.last().cloned();
        let recorded = state
            .orchestrator
            .dispatch_json(json!({
                "type": "thread.created.record",
                "commandId": command_id(caller, &key, "record-created-thread", index),
                "parentThreadId": thread.thread_id,
                "parentRunId": parent_run["id"],
                "parentNodeId": parent_run["rootNodeId"],
                "targetThreadId": thread_id,
                "targetRunId": run.as_ref().map_or(Value::Null, |r| r["id"].clone()),
            }))
            .await;
        if let Err(error) = recorded {
            return Err(failure(
                "orchestration_error",
                &format!(
                    "Unable to record thread {} in the parent timeline: {}",
                    index + 1,
                    dispatch_error(error)
                ),
            ));
        }
        if !replay && caller.flags.thread_groups {
            super::launch::group_spawned_thread(state, &thread.thread_id, &thread_id).await;
        }
        let title = str_field(&made, "title").unwrap_or_default().to_owned();
        created.push(json!({
            "threadId": thread_id,
            "link": thread_link(&state.environment_id, &thread_id, Some(&title)),
            "runId": run.as_ref().map_or(Value::Null, |r| r["id"].clone()),
            "status": run.as_ref().map_or(json!("idle"), |r| r["status"].clone()),
            "title": title,
            "createdBy": made["createdBy"],
            "creationSource": made["creationSource"],
            "providerInstanceId": selection["instanceId"],
            "model": selection["model"],
        }));
    }
    ok(json!({"threads": created}))
}
