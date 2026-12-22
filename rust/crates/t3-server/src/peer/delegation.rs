//! `RemoteDelegation`: `delegate_task` to a linked environment. The task's child is an ordinary
//! thread there, launched through the link; the parent here records the task without a child
//! thread, and a follower completes it when the thread there ends, so the parent wakes as it
//! would for a child here.

use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

use serde_json::{Map, Value, json};
use tokio::sync::broadcast::error::RecvError;

use super::forward;
use crate::SharedState;
use crate::mcp::tools::delegate::{latest_active_run, stable_command_id, task_prompt};
use crate::mcp::tools::modes::{
    provider_option_descriptors, resolve_interaction_mode, resolve_runtime_mode,
    without_agent_mode_picks,
};
use crate::mcp::tools::threads::uri_component;
use crate::mcp::tools::{access, failure, ok};
use crate::mcp::{Caller, Flags, ThreadCaller, ToolResult};
use crate::orchestration::delegation::{subagents, task_node_id};
use crate::orchestration::delivery::with_executed_model_note;
use crate::orchestration::engine::Published;
use crate::orchestration::mutations::{load_thread, runs};
use crate::orchestration::remote_task::{
    Completion, follow_up_owner_run, open_remote_tasks, remote_task, runs_in,
};
use crate::orchestration::str_field;
use crate::server_config::{read_providers, read_settings};

/// How long one follow of a remote task waits on its thread there before checking again.
const FOLLOW_WAIT_MS: u64 = 45_000;
const PENDING_WAIT_MS: u64 = 15_000;
const FOLLOW_FIRST_BACKOFF: Duration = Duration::from_secs(2);
const FOLLOW_MAX_BACKOFF: Duration = Duration::from_secs(5 * 60);
/// A follower that panics this many times in a row fails its task instead of retrying.
const FOLLOW_MAX_DEFECTS: u32 = 3;

/// A task's thread there that ended without a reply.
const NO_REPLY: &str = "(The thread in the linked environment ended without a reply.)";

fn orchestration_error(message: impl std::fmt::Display) -> Value {
    failure("orchestration_error", &message.to_string())
}

fn text<'a>(value: &'a Value, key: &str) -> &'a str {
    str_field(value, key).unwrap_or_default()
}

fn object(value: Value) -> Map<String, Value> {
    match value {
        Value::Object(fields) => fields,
        _ => Map::new(),
    }
}

async fn read<T: Send + 'static>(
    state: &SharedState,
    read: impl FnOnce(&rusqlite::Connection) -> Result<T, crate::orchestration::engine::Refusal>
    + Send
    + 'static,
) -> Result<T, Value> {
    state
        .orchestrator
        .engine
        .read(move |connection| Ok(read(connection)))
        .await
        .map_err(orchestration_error)?
        .map_err(|refusal| orchestration_error(refusal.0))
}

/// `resolveRemoteProject`: the peer's project with this thread's repository, or the one the
/// caller named.
async fn remote_project(
    state: &SharedState,
    caller: &Caller,
    environment_id: &str,
    parent_project: &str,
    requested: Option<&str>,
) -> Result<String, Value> {
    if let Some(requested) = requested {
        return Ok(requested.to_owned());
    }
    let id = parent_project.to_owned();
    let root = state
        .orchestrator
        .engine
        .read(move |connection| crate::orchestration::runtime::read_project_row(connection, &id))
        .await
        .ok()
        .flatten()
        .and_then(|project| str_field(&project, "workspaceRoot").map(str::to_owned));
    let identity = match &root {
        Some(root) => crate::forge::identity::resolve(root).await,
        None => None,
    };
    let Some(key) = identity.as_ref().and_then(|i| str_field(i, "canonicalKey")) else {
        return Err(failure(
            "target_required",
            "Pass target.projectId: this thread's project has no repository to match there.",
        ));
    };
    let mut matches: Vec<(String, String)> = Vec::new();
    let mut cursor = json!(0);
    while !cursor.is_null() {
        let listed = forward::call(
            state,
            caller,
            "t3_project_list",
            environment_id,
            object(json!({"cursor": cursor, "limit": 100})),
        )
        .await?;
        for project in listed["projects"].as_array().into_iter().flatten() {
            if project["repositoryIdentity"]["canonicalKey"] == key {
                matches.push((text(project, "id").into(), text(project, "title").into()));
            }
        }
        cursor = listed["nextCursor"].clone();
    }
    match matches.as_slice() {
        [(id, _)] => Ok(id.clone()),
        [] => Err(failure(
            "invalid_request",
            &format!(
                "No project there has this repository ({key}). Pass target.projectId; t3_project_list with this environmentId lists them. To bring the repository there, use t3_project_clone and then t3_project_create with this environmentId."
            ),
        )),
        several => {
            let named: Vec<String> = several
                .iter()
                .map(|(id, title)| format!("{title} ({id})"))
                .collect();
            Err(failure(
                "invalid_request",
                &format!(
                    "Several projects there have this repository: {}. Pass target.projectId.",
                    named.join(", ")
                ),
            ))
        }
    }
}

/// `resolveRemoteInstance`: the instance there of the driver the caller named, preferring the
/// one this thread runs on.
async fn remote_instance(
    state: &SharedState,
    caller: &Caller,
    environment_id: &str,
    driver: &str,
    requested: Option<&str>,
    inherited: &str,
) -> Result<String, Value> {
    let capabilities = forward::call(
        state,
        caller,
        "orchestrator_capabilities",
        environment_id,
        Map::new(),
    )
    .await?;
    let providers = capabilities["providers"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    if let Some(requested) = requested {
        let named = providers
            .iter()
            .find(|provider| provider["providerInstanceId"] == requested);
        if let Some(named) = named.filter(|named| named["driverKind"] != driver) {
            return Err(failure(
                "invalid_request",
                &format!(
                    "Provider instance {requested} there uses driver {}, not {driver}.",
                    text(named, "driverKind")
                ),
            ));
        }
        return Ok(requested.to_owned());
    }
    let candidates: Vec<&str> = providers
        .iter()
        .filter(|p| p["driverKind"] == driver && p["canRunChildTask"] == true)
        .map(|p| text(p, "providerInstanceId"))
        .collect();
    candidates
        .iter()
        .find(|id| **id == inherited)
        .or(candidates.first())
        .map(|id| (*id).to_owned())
        .ok_or_else(|| {
            failure(
                "provider_unavailable",
                &format!(
                    "No instance of driver {driver} there can run a child task. orchestrator_capabilities with this environmentId lists its providers."
                ),
            )
        })
}

/// `RemoteDelegation.delegate`: launches the thread there and records the task here.
#[allow(clippy::too_many_lines)]
pub async fn delegate(
    state: &SharedState,
    caller: &Caller,
    thread: &ThreadCaller,
    environment_id: &str,
    target: &Value,
    title: Option<&str>,
    args: &Value,
) -> Result<String, Value> {
    let parent_id = thread.thread_id.as_str();
    let (id, for_runs) = (parent_id.to_owned(), parent_id.to_owned());
    let (parent, parent_runs) = read(state, move |connection| {
        Ok((load_thread(connection, &id)?, runs(connection, &for_runs)?))
    })
    .await
    .map_err(|_| failure("thread_not_found", "The calling thread was not found."))?;
    let parent_run = latest_active_run(&parent_runs)
        .filter(|run| {
            !run["rootNodeId"].is_null()
                && run["providerInstanceId"] == thread.provider_instance_id.as_str()
        })
        .ok_or_else(|| {
            failure(
                "parent_not_active",
                "Delegated tasks require an active run owned by this MCP provider session.",
            )
        })?;
    // A worktree there would branch from a commit this checkout has and the other may not, so a
    // remote task runs in that project's checkout.
    if str_field(args, "isolation") == Some("worktree") {
        return Err(failure(
            "invalid_request",
            "A task in a linked environment runs in that project's checkout; isolation \"worktree\" is not supported there. Omit isolation, or use t3_thread_launch with environmentId and a worktree workspaceStrategy.",
        ));
    }
    let inherited = &parent["modelSelection"];
    let inherited_instance = text(inherited, "instanceId");
    let instance = match str_field(target, "driverKind") {
        None => str_field(target, "providerInstanceId")
            .unwrap_or(inherited_instance)
            .to_owned(),
        Some(driver) => {
            remote_instance(
                state,
                caller,
                environment_id,
                driver,
                str_field(target, "providerInstanceId"),
                inherited_instance,
            )
            .await?
        }
    };
    let model = str_field(target, "model")
        .or_else(|| (instance == inherited_instance).then(|| text(inherited, "model")))
        .ok_or_else(|| {
            failure(
                "target_required",
                "Pass target.model from orchestrator_capabilities with this environmentId.",
            )
        })?;
    let own_mode = text(&parent, "runtimeMode");
    let options = match target.get("options").filter(|options| !options.is_null()) {
        Some(options) => Some(options.clone()),
        None => {
            let held = (instance == inherited_instance && inherited["model"] == model)
                .then(|| inherited.get("options").filter(|o| !o.is_null()))
                .flatten();
            match held {
                None => None,
                // Only full access may pick an agent's own mode there, and the other side
                // cannot see that this thread already runs in one.
                Some(held)
                    if own_mode == "full-access"
                        && matches!(
                            super::get(state, environment_id).await,
                            Ok(Some(link)) if link.access == "full-access"
                        ) =>
                {
                    Some(held.clone())
                }
                Some(held) => {
                    let settings = read_settings(&state.config.settings_path());
                    let providers = read_providers(&state.config.caches_dir(), &settings);
                    let provider = providers
                        .iter()
                        .find(|provider| provider["instanceId"] == instance.as_str());
                    Some(without_agent_mode_picks(
                        held,
                        &provider_option_descriptors(provider),
                    ))
                }
            }
        }
    };
    // Modes asked for are checked against this thread. Omitted ones are left to the other side,
    // which inherits this thread's modes capped by the link's access.
    let asked = |key: &str| str_field(args, key).filter(|mode| *mode != "inherit");
    let runtime_mode = asked("runtimeMode")
        .map(|mode| resolve_runtime_mode(own_mode, Some(mode), None))
        .transpose()?;
    let interaction_mode = asked("interactionMode")
        .map(|mode| resolve_interaction_mode(text(&parent, "interactionMode"), Some(mode)))
        .transpose()?;
    let project = remote_project(
        state,
        caller,
        environment_id,
        text(&parent, "projectId"),
        str_field(target, "projectId"),
    )
    .await?;
    // One key for the launch there and the record here, so a retry finds both.
    let key = str_field(args, "clientRequestId")
        .map_or_else(|| uuid::Uuid::new_v4().to_string(), str::to_owned);
    let task = task_prompt(args);
    let parent_title = text(&parent, "title");
    let launch_title = title.unwrap_or(parent_title);
    let mut selection = json!({"instanceId": instance, "model": model});
    if let Some(options) = options {
        selection["options"] = options;
    }
    let mut launch = json!({
        "projectId": project,
        "title": launch_title,
        "modelSelection": selection,
        "message": task,
        "clientRequestId": format!("delegate:{parent_id}:{key}"),
        // The thread there shows it is this thread's subagent, with a way back.
        "delegatedFrom": {
            "environmentId": state.environment_id,
            "threadId": parent_id,
            "title": parent_title,
        },
    });
    if let Some(mode) = runtime_mode {
        launch["runtimeMode"] = json!(mode);
    }
    if let Some(mode) = interaction_mode {
        launch["interactionMode"] = json!(mode);
    }
    let launched = forward::call(
        state,
        caller,
        "t3_thread_launch",
        environment_id,
        object(launch),
    )
    .await?;
    let label = match super::get(state, environment_id).await {
        Ok(Some(link)) => link.label,
        _ => environment_id.to_owned(),
    };
    let mut remote_child = json!({
        "environmentId": environment_id,
        "threadId": launched["threadId"],
        "label": label,
        "title": launch_title,
    });
    if !launched["runId"].is_null() {
        remote_child["runId"] = launched["runId"].clone();
    }
    let command_id = stable_command_id(caller, &key, "remote-delegate");
    let mut command = json!({
        "type": "delegated_task.remote.request",
        "commandId": command_id,
        "parentThreadId": parent_id,
        "parentRunId": parent_run["id"],
        "parentNodeId": parent_run["rootNodeId"],
        "task": task,
        // The driver runs there; this side only labels the task with it.
        "driver": "remote",
        "modelSelection": launched["modelSelection"],
        "remoteChild": remote_child,
        "completionWake":
            if str_field(args, "mode") == Some("wait") { "settled_only" } else { "always" },
    });
    if let Some(title) = title {
        command["title"] = json!(title);
    }
    if let Err(error) = state.orchestrator.dispatch_server_json(command).await {
        eprintln!("remote delegation from {parent_id} was not recorded: {error}");
        // Nothing here follows a thread the task was never recorded for, so stop it there.
        let there = follow_caller(parent_id, &thread.provider_instance_id);
        if let Err(error) = stop_there(state, &there, &remote_child, "stop", None).await {
            eprintln!("remote delegation from {parent_id} was not stopped there: {error}");
        }
        return Err(orchestration_error("Unable to record the delegated task."));
    }
    let task_id = task_node_id(&command_id);
    follow_one(state, parent_id, &task_id);
    Ok(task_id)
}

/// `RemoteDelegation.followUp`: a send there that started or queued a run on the thread of a
/// finished task is a new task, whose id the send returns.
pub async fn follow_up(
    state: &SharedState,
    caller: &Caller,
    environment_id: &str,
    args: &Map<String, Value>,
    mut sent: Value,
) -> ToolResult {
    // A steer joins a run that is already some task's, or no one's.
    let delivery = text(&sent, "delivery");
    let Some(thread) = caller
        .thread
        .as_ref()
        .filter(|_| matches!(delivery, "started" | "queued"))
    else {
        return ok(sent);
    };
    let parent_id = thread.thread_id.as_str();
    let there = text(&sent, "threadId").to_owned();
    let (id, environment, child) = (
        parent_id.to_owned(),
        environment_id.to_owned(),
        there.clone(),
    );
    let records = read(state, move |connection| {
        let finished = subagents(connection, &id)?
            .into_iter()
            .find(|task| runs_in(task, &environment, &child) && !task["result"].is_null());
        Ok((
            finished,
            follow_up_owner_run(&runs(connection, &id)?).cloned(),
        ))
    })
    .await;
    let Ok((Some(finished), Some(parent_run))) = records else {
        return ok(sent);
    };
    if finished["model"].is_null() || parent_run["rootNodeId"].is_null() {
        return ok(sent);
    }
    // The message id there is the send's, so a retry that reached the same send records once.
    let command_id = format!(
        "command:remote-followup:{}:{}:{}",
        uri_component(parent_id),
        uri_component(environment_id),
        uri_component(text(&sent, "messageId"))
    );
    let mut command = json!({
        "type": "delegated_task.remote.request",
        "commandId": command_id,
        "parentThreadId": parent_id,
        "parentRunId": parent_run["id"],
        "parentNodeId": parent_run["rootNodeId"],
        "task": args.get("message"),
        "driver": finished["driver"],
        "modelSelection": {
            "instanceId": finished["providerInstanceId"],
            "model": finished["model"],
        },
        "remoteChild": {
            "environmentId": environment_id,
            "threadId": there,
            "label": finished["remoteChild"]["label"],
            "runId": sent["runId"],
        },
        "completionWake": "always",
    });
    if !finished["title"].is_null() {
        command["title"] = finished["title"].clone();
    }
    if delivery == "queued" {
        command["queued"] = json!(true);
    }
    if let Err(error) = state.orchestrator.dispatch_server_json(command).await {
        eprintln!("remote follow-up of {parent_id} was not recorded: {error}");
        return Err(orchestration_error(
            if args.contains_key("clientRequestId") {
                "The message was sent, but its task was not recorded; send it again with the same clientRequestId to record it."
            } else {
                "The message was sent, but its task was not recorded; read the thread for its answer instead of sending it again."
            },
        ));
    }
    let task_id = task_node_id(&command_id);
    follow_one(state, parent_id, &task_id);
    sent["taskId"] = json!(task_id);
    ok(sent)
}

/// `followScope`: how this environment reaches a task's thread there, under one namespace per
/// parent, so a stop sent again after a restart or a dropped route is recorded there once.
fn follow_caller(parent_id: &str, instance: &str) -> Caller {
    Caller {
        thread_id: Some(parent_id.to_owned()),
        capabilities: vec!["orchestration".to_owned()],
        thread: Some(ThreadCaller {
            thread_id: parent_id.to_owned(),
            provider_session_id: format!("remote-task:{parent_id}"),
            provider_instance_id: instance.to_owned(),
            subagent: false,
        }),
        client: None,
        flags: Flags::default(),
        exposure: None,
        direct_tools: false,
        origin: None,
        input: crate::mcp::client_input::InputSlot::default(),
    }
}

async fn interrupt(
    state: &SharedState,
    there: &Caller,
    remote: &Value,
    scope: (&str, Value),
    key: &str,
    reason: Option<&str>,
) -> Result<(), Value> {
    let child = text(remote, "threadId");
    let mut input = json!({
        "threadId": child,
        "clientRequestId": format!("{key}:{child}"),
    });
    input[scope.0] = scope.1;
    if let Some(reason) = reason {
        input["reason"] = json!(reason);
    }
    forward::forward(
        state,
        there,
        "t3_thread_interrupt",
        text(remote, "environmentId"),
        object(input),
    )
    .await
    .map(|_| ())
}

/// `stopThere`: stops the task's thread there as its Stop button does.
async fn stop_there(
    state: &SharedState,
    there: &Caller,
    remote: &Value,
    key: &str,
    reason: Option<&str>,
) -> Result<(), Value> {
    interrupt(state, there, remote, ("stop", json!(true)), key, reason).await
}

async fn read_there(
    state: &SharedState,
    there: &Caller,
    remote: &Value,
    mut input: Value,
) -> Result<Value, Value> {
    input["threadId"] = remote["threadId"].clone();
    forward::forward(
        state,
        there,
        "t3_thread_read",
        text(remote, "environmentId"),
        object(input),
    )
    .await
}

fn listed_run<'a>(read: &'a Value, run_id: &Value) -> Option<&'a Value> {
    read["recentRuns"]
        .as_array()?
        .iter()
        .find(|run| run["runId"] == *run_id)
}

/// `stopTaskThere`: a follow-up whose run there is still queued shares the thread with other
/// runs, so only that run is cancelled, as is one too old to be listed that is not the thread's
/// active run.
async fn stop_task_there(
    state: &SharedState,
    there: &Caller,
    remote: &Value,
    key: &str,
    reason: Option<&str>,
) -> Result<(), Value> {
    let run_id = &remote["runId"];
    if run_id.is_null() {
        return stop_there(state, there, remote, key, reason).await;
    }
    let read = read_there(state, there, remote, json!({"limit": 1, "runLimit": 50})).await?;
    let run_scoped = match listed_run(&read, run_id) {
        Some(run) => run["status"] == "queued",
        None => read["thread"]["activeRunId"] != *run_id,
    };
    if run_scoped {
        interrupt(state, there, remote, ("runId", run_id.clone()), key, reason).await
    } else {
        stop_there(state, there, remote, key, reason).await
    }
}

struct Reply {
    text: Option<String>,
    executed_model: Option<String>,
}

fn last_item(read: &Value, kind: &str, run_id: &Value) -> Option<Value> {
    read["items"]
        .as_array()?
        .iter()
        .rev()
        .find(|item| item["type"] == kind && (run_id.is_null() || item["runId"] == *run_id))
        .cloned()
}

/// `lastReply`: the last reply `run_id` gave on the task's thread there, read whole. A failed
/// run prefers its error from the activity view.
async fn last_reply(
    state: &SharedState,
    there: &Caller,
    remote: &Value,
    run_id: &Value,
    failed: bool,
    probe_success: bool,
) -> Result<Reply, Value> {
    let mut reply = None;
    let mut error = None;
    // Linked peers read newest first without a cursor, so this scan runs forward. It starts
    // after position 0, the message that started the thread; older peers refuse -1.
    let mut after = 0;
    let mut run: Option<Value> = None;
    let mut remaining = 0;
    let mut tail_probed = false;
    loop {
        let read = read_there(
            state,
            there,
            remote,
            json!({
                "view": if failed { "activity" } else { "messages" },
                "limit": 100,
                "runLimit": 50,
                // Keep the first and expected final activity pages whole. A result on a middle
                // page then needs an extra text read after the scan.
                "maxCharsPerItem": if failed && remaining > 100 { 1 } else { 20_000 },
                "afterPosition": after,
            }),
        )
        .await?;
        run = run.or_else(|| listed_run(&read, run_id).cloned());
        reply = last_item(&read, "assistant_message", run_id).or(reply);
        if failed {
            error = last_item(&read, "error", run_id).or(error);
        }
        let Some(next) = read["nextPosition"]
            .as_i64()
            .filter(|_| read["hasMore"] == true)
        else {
            break;
        };
        let count = read["thread"]["itemCount"].as_i64().unwrap_or(0);
        if !failed && probe_success && !tail_probed {
            tail_probed = true;
            let tail_position = (count - 1).div_euclid(100) * 100 - 1;
            if tail_position > next {
                let tail = read_there(
                    state,
                    there,
                    remote,
                    json!({
                        "view": "messages",
                        "limit": 100,
                        "maxCharsPerItem": 20_000,
                        "afterPosition": tail_position,
                    }),
                )
                .await?;
                if tail["hasMore"] != true
                    && let Some(tail_reply) = last_item(&tail, "assistant_message", run_id)
                {
                    reply = Some(tail_reply);
                    break;
                }
            }
        }
        after = next;
        remaining = count - after - 1;
    }
    let executed_model = run
        .as_ref()
        .and_then(|run| str_field(run, "executedModel"))
        .map(str::to_owned);
    let Some(reply) = error.or(reply) else {
        return Ok(Reply {
            text: None,
            executed_model,
        });
    };
    let mut full = text(&reply, "text").to_owned();
    let next_offset = |item: &Value| {
        (item["textTruncated"] == true)
            .then(|| item["nextTextOffset"].as_i64())
            .flatten()
    };
    let mut offset = next_offset(&reply);
    while let Some(at) = offset {
        let rest = read_there(
            state,
            there,
            remote,
            json!({
                "itemId": reply["itemId"],
                "textOffset": at,
                "maxCharsPerItem": 20_000,
                "runLimit": 1,
            }),
        )
        .await?;
        let part = &rest["items"][0];
        if part.is_null() {
            break;
        }
        full.push_str(text(part, "text"));
        offset = next_offset(part);
    }
    Ok(Reply {
        text: Some(match &run {
            None => full,
            Some(run) => {
                with_executed_model_note(full, text(run, "model"), executed_model.as_deref())
            }
        }),
        executed_model,
    })
}

async fn read_task(
    state: &SharedState,
    parent_id: &str,
    task_id: &str,
) -> Result<Option<Value>, Value> {
    let (parent, task) = (parent_id.to_owned(), task_id.to_owned());
    read(state, move |connection| {
        remote_task(connection, &parent, &task)
    })
    .await
}

/// `complete`: each attempt is its own command, so a failed one never blocks the next; a report
/// refused because the task already has its result is done.
async fn complete(state: &SharedState, completion: Completion<'_>) -> Result<(), Value> {
    let (parent_id, task_id) = (completion.parent_thread_id, completion.task_id);
    let command = completion.command(&format!(
        "command:remote-task-complete:{task_id}:{}",
        uuid::Uuid::new_v4()
    ));
    let Err(error) = state.orchestrator.dispatch_server_json(command).await else {
        return Ok(());
    };
    match read_task(state, parent_id, task_id).await? {
        Some(task) if !task["result"].is_null() => Ok(()),
        _ => Err(orchestration_error(error)),
    }
}

fn terminal_status(status: &str) -> &'static str {
    match status {
        "completed" => "completed",
        "failed" => "failed",
        "interrupted" => "interrupted",
        _ => "cancelled",
    }
}

fn is_terminal(status: &str) -> bool {
    matches!(
        status,
        "completed" | "failed" | "cancelled" | "interrupted" | "rolled_back"
    )
}

/// `settled`: a cancel or Stop that landed while the reply was read still owes a stop there; the
/// next look sends it.
async fn settled(state: &SharedState, parent_id: &str, task_id: &str) -> Result<bool, Value> {
    Ok(read_task(state, parent_id, task_id)
        .await?
        .is_some_and(|task| task["remoteChild"]["stoppedThere"] == true))
}

/// Whether another task that ran beside this one uses the same thread there.
async fn shares_thread(state: &SharedState, parent_id: &str, task: &Value) -> Result<bool, Value> {
    let parent = parent_id.to_owned();
    let tasks = read(state, move |connection| subagents(connection, &parent)).await?;
    let recorded = str_field(task, "startedAt").and_then(crate::time::parse_iso);
    let remote = &task["remoteChild"];
    Ok(tasks.iter().any(|other| {
        other["id"] != task["id"]
            && runs_in(
                other,
                text(remote, "environmentId"),
                text(remote, "threadId"),
            )
            // One that settled before this was recorded ran before it there.
            && match (
                recorded,
                str_field(other, "completedAt").and_then(crate::time::parse_iso),
            ) {
                (Some(recorded), Some(completed)) => completed > recorded,
                _ => true,
            }
    }))
}

/// `followOnce`: one wait on the task's thread there; true once the task here is done.
#[allow(clippy::too_many_lines)]
async fn follow_once(
    state: SharedState,
    parent_id: String,
    task_id: String,
) -> Result<bool, Value> {
    let (state, parent_id, task_id) = (&state, parent_id.as_str(), task_id.as_str());
    let mut updates = state.orchestrator.engine.subscribe();
    let Some(task) = read_task(state, parent_id, task_id).await? else {
        return Ok(true);
    };
    let id = parent_id.to_owned();
    let parent = read(state, move |connection| load_thread(connection, &id)).await?;
    let remote = &task["remoteChild"];
    let there = follow_caller(parent_id, text(&parent, "providerInstanceId"));
    let report = |status, result| Completion {
        parent_thread_id: parent_id,
        task_id,
        status,
        result,
        executed_model: None,
        stopped_there: Some("ran-out"),
        stop_count: None,
    };
    // Ended here, maybe while this follower backed off or before a restart: it still has to be
    // stopped there. So does one its parent here was stopped after, for what followed there.
    if !task["result"].is_null() {
        let status = text(&task, "status");
        let owes_stop = remote["stoppedThere"] == false
            || (matches!(status, "cancelled" | "interrupted") && remote["stoppedThere"] != true);
        if !owes_stop {
            return Ok(true);
        }
        let count = remote["stopCount"].as_i64();
        let mut key = count.map_or_else(|| "stop".to_owned(), |count| format!("stop-{count}"));
        // Named for its run too: a follow-up task shares the thread there and counts its own
        // stops.
        if let Some(run) = str_field(remote, "runId") {
            key = format!("{key}:{run}");
        }
        match stop_task_there(state, &there, remote, &key, None).await {
            // Its thread there now runs above what this side may touch; no retry changes that.
            Err(error)
                if matches!(
                    str_field(&error, "code"),
                    Some("runtime_mode_escalation_denied" | "interaction_mode_escalation_denied")
                ) =>
            {
                eprintln!(
                    "a linked environment refused to stop delegated task {task_id}: {}",
                    text(&error, "message")
                );
            }
            stopped => stopped?,
        }
        complete(
            state,
            Completion {
                stopped_there: Some("stopped"),
                stop_count: count,
                ..report(terminal_status(status), text(&task, "result"))
            },
        )
        .await?;
        return settled(state, parent_id, task_id).await;
    }
    let pending = task["status"] == "pending";
    let mut wait = json!({
        "threadId": remote["threadId"],
        // A wait there ends only with the run, so a queued one is looked at again soon to see
        // it start.
        "timeoutMs": if pending { PENDING_WAIT_MS } else { FOLLOW_WAIT_MS },
        // A thread there whose run ended may still be waiting on its own tasks to wake it.
        "untilDelegatedWorkSettled": true,
    });
    if !remote["runId"].is_null() {
        wait["runId"] = remote["runId"].clone();
    }
    let ended_here = async {
        loop {
            match updates.recv().await {
                Ok(published) => {
                    if let Published::Thread { thread_id, events } = &*published
                        && thread_id == parent_id
                        && events.iter().any(|stored| {
                            stored.event.kind == "subagent.updated"
                                && stored.event.payload["id"] == task_id
                                && !stored.event.payload["result"].is_null()
                        })
                    {
                        return;
                    }
                }
                Err(RecvError::Lagged(_)) => return,
                Err(RecvError::Closed) => std::future::pending::<()>().await,
            }
        }
    };
    let waited = tokio::select! {
        waited = forward::forward(
            state,
            &there,
            "t3_thread_wait",
            text(remote, "environmentId"),
            object(wait),
        ) => waited?,
        // The next look reads the result and stops it there.
        () = ended_here => return Ok(false),
    };
    let waited_status = text(&waited, "status");
    if waited["timedOut"] == true {
        if pending && waited_status != "queued" {
            let started = state
                .orchestrator
                .dispatch_server_json(json!({
                    "type": "delegated_task.remote.start",
                    "commandId": format!("command:remote-task-start:{task_id}"),
                    "parentThreadId": parent_id,
                    "taskId": task_id,
                }))
                .await;
            // A result or a cancel recorded meanwhile ended it here first.
            if let Err(error) = started
                && read_task(state, parent_id, task_id)
                    .await?
                    .is_some_and(|task| task["status"] == "pending")
            {
                return Err(orchestration_error(error));
            }
        }
        return Ok(false);
    }
    // A task recorded without its run waits on the thread's latest; a thread there with none has
    // nothing left to wait for.
    if waited["runId"].is_null() {
        let reply = last_reply(state, &there, remote, &Value::Null, false, true).await?;
        let status = if reply.text.is_some() {
            "completed"
        } else {
            "failed"
        };
        let result = reply.text.as_deref();
        complete(
            state,
            report(
                status,
                result.unwrap_or("The thread in the linked environment has no run to follow."),
            ),
        )
        .await?;
        return settled(state, parent_id, task_id).await;
    }
    if !is_terminal(waited_status) {
        return Ok(false);
    }
    // A peer without `runScopedThreadWait` names the thread's latest answer, which may be another
    // open follow-up's run. While another task shares the thread, this task's answer is then its
    // own run's, the one waited on.
    let result_run = &waited["resultRun"];
    let named_other = !result_run.is_null() && result_run["runId"] != waited["runId"];
    let shared = named_other
        && shares_thread(state, parent_id, &task).await?
        // A lookup that fails is retried with the wait rather than read as an older peer.
        && super::resolve(state, text(remote, "environmentId"))
            .await
            .map_err(|error| orchestration_error(&error.message))?
            .capabilities["runScopedThreadWait"]
            != true;
    let result_run = if result_run.is_null() || shared {
        &waited
    } else {
        result_run
    };
    let status = text(result_run, "status");
    let reply = last_reply(
        state,
        &there,
        remote,
        &result_run["runId"],
        status == "failed",
        status == "completed",
    )
    .await?;
    complete(
        state,
        Completion {
            executed_model: reply.executed_model.as_deref(),
            ..report(
                terminal_status(status),
                reply.text.as_deref().unwrap_or(NO_REPLY),
            )
        },
    )
    .await?;
    settled(state, parent_id, task_id).await
}

/// `finalReason`: why following a task can never succeed, if that is what `error` means.
async fn final_reason(state: &SharedState, task: Option<&Value>, error: &Value) -> Option<String> {
    let message = text(error, "message").to_owned();
    match text(error, "code") {
        "capability_denied" | "thread_not_found" | "run_not_found" => Some(message),
        // A link forgotten here only reads as a bad request.
        "invalid_request" => match task {
            None => Some(message),
            Some(task) => {
                let link = super::get(state, text(&task["remoteChild"], "environmentId")).await;
                matches!(link, Ok(None)).then_some(message)
            }
        },
        _ => None,
    }
}

/// `follow`: waits for the task's run there to end, completes the task here, and stops it there
/// if it ended here first. Anything that may pass (the other machine asleep, a dropped route) is
/// retried with back-off.
async fn follow(state: &SharedState, parent_id: &str, task_id: &str) {
    let mut backoff = FOLLOW_FIRST_BACKOFF;
    let mut defects = 0;
    loop {
        let look = follow_once(state.clone(), parent_id.to_owned(), task_id.to_owned());
        match tokio::spawn(look).await {
            Ok(Ok(true)) => return,
            Ok(Ok(false)) => {
                defects = 0;
                continue;
            }
            Ok(Err(error)) => {
                defects = 0;
                let task = read_task(state, parent_id, task_id).await.ok().flatten();
                if let Some(reason) = final_reason(state, task.as_ref(), &error).await {
                    // Gone there, or no link to reach it by: nothing left to stop there.
                    let completed = complete(
                        state,
                        Completion {
                            parent_thread_id: parent_id,
                            task_id,
                            status: "failed",
                            result: &reason,
                            executed_model: None,
                            stopped_there: Some("stopped"),
                            stop_count: task
                                .as_ref()
                                .and_then(|task| task["remoteChild"]["stopCount"].as_i64()),
                        },
                    )
                    .await;
                    if completed.is_ok() {
                        return;
                    }
                }
            }
            Err(error) => {
                eprintln!("a remote task's follower failed: {error}");
                defects += 1;
            }
        }
        if defects >= FOLLOW_MAX_DEFECTS {
            give_up(state, parent_id, task_id).await;
            return;
        }
        tokio::time::sleep(backoff).await;
        backoff = (backoff * 2).min(FOLLOW_MAX_BACKOFF);
    }
}

async fn give_up(state: &SharedState, parent_id: &str, task_id: &str) {
    let mut backoff = FOLLOW_FIRST_BACKOFF;
    loop {
        let task = match read_task(state, parent_id, task_id).await {
            // A task with its result keeps it; completing it again would owe another stop there.
            Ok(None) => return,
            Ok(Some(task)) if !task["result"].is_null() => return,
            Ok(Some(task)) => Some(task),
            Err(_) => None,
        };
        if let Some(task) = task {
            let remote = &task["remoteChild"];
            let result = format!(
                "Following the thread {} in {} failed repeatedly, so it may still run there (task_cancel stops it).",
                text(remote, "threadId"),
                text(remote, "label")
            );
            let completion = Completion {
                parent_thread_id: parent_id,
                task_id,
                status: "failed",
                result: &result,
                executed_model: None,
                stopped_there: None,
                stop_count: None,
            };
            if complete(state, completion).await.is_ok() {
                return;
            }
        }
        tokio::time::sleep(backoff).await;
        backoff = (backoff * 2).min(FOLLOW_MAX_BACKOFF);
    }
}

/// Tasks being followed, and whether each was asked for again meanwhile.
fn following() -> std::sync::MutexGuard<'static, HashMap<String, bool>> {
    static FOLLOWING: OnceLock<Mutex<HashMap<String, bool>>> = OnceLock::new();
    FOLLOWING
        .get_or_init(Mutex::default)
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// `followOne`: follows a task at most once at a time. Asked again while it runs, it looks once
/// more before it ends, so a stop owed meanwhile is not missed.
fn follow_one(state: &SharedState, parent_id: &str, task_id: &str) {
    {
        let mut following = following();
        if let Some(again) = following.get_mut(task_id) {
            *again = true;
            return;
        }
        following.insert(task_id.to_owned(), false);
    }
    let (state, parent_id, task_id) = (state.clone(), parent_id.to_owned(), task_id.to_owned());
    tokio::spawn(async move {
        loop {
            follow(&state, &parent_id, &task_id).await;
            let mut following = following();
            match following.get_mut(&task_id) {
                Some(again) if *again => *again = false,
                _ => {
                    following.remove(&task_id);
                    return;
                }
            }
        }
    });
}

/// `RemoteDelegation.cancel`: stops the task's thread there, then completes it here as
/// cancelled. A task that has its result keeps it; its thread there is still stopped.
pub async fn cancel(
    state: &SharedState,
    caller: &Caller,
    thread: &ThreadCaller,
    task: &Value,
    args: &Value,
) -> ToolResult {
    let remote = &task["remoteChild"];
    let (parent_id, task_id) = (text(task, "threadId"), text(task, "id"));
    let reason = str_field(args, "reason");
    let there = follow_caller(&thread.thread_id, &thread.provider_instance_id);
    // A later cancel stops what started there since; a retry of this one, nothing new.
    let request = str_field(args, "clientRequestId")
        .map_or_else(|| uuid::Uuid::new_v4().to_string(), str::to_owned);
    let key = format!(
        "cancel:{}:{request}",
        uri_component(&caller.request_namespace())
    );
    let stop_count = remote["stopCount"].as_i64();
    if !task["result"].is_null() {
        let status = terminal_status(text(task, "status"));
        // Best effort: the result stands whether or not the stop gets there.
        let stopped = match stop_there(state, &there, remote, &key, reason).await {
            Ok(()) => {
                complete(
                    state,
                    Completion {
                        parent_thread_id: parent_id,
                        task_id,
                        status,
                        result: text(task, "result"),
                        executed_model: None,
                        stopped_there: Some("stopped"),
                        stop_count,
                    },
                )
                .await
            }
            Err(error) => Err(error),
        };
        if let Err(error) = stopped {
            eprintln!("finished remote task {task_id} was not stopped there: {error}");
        }
        return ok(json!({"taskId": task_id, "status": status}));
    }
    // A link that is gone or a machine that is down still cancels the task here; its follower
    // keeps trying to stop it there, across restarts.
    let unstopped = stop_task_there(state, &there, remote, &key, reason)
        .await
        .err();
    let cancelled = reason.map_or_else(
        || "Cancelled.".to_owned(),
        |reason| format!("Cancelled: {reason}"),
    );
    let result = match &unstopped {
        None => cancelled,
        Some(error) => format!(
            "{cancelled} It could not be stopped in {} and may still run there: {}",
            text(remote, "label"),
            text(error, "message")
        ),
    };
    complete(
        state,
        Completion {
            parent_thread_id: parent_id,
            task_id,
            status: "cancelled",
            result: &result,
            executed_model: None,
            stopped_there: unstopped.is_none().then_some("stopped"),
            stop_count,
        },
    )
    .await
    .map_err(|error| {
        eprintln!("cancelling remote task {task_id} was not recorded: {error}");
        orchestration_error("Unable to record the cancellation.")
    })?;
    ok(json!({"taskId": task_id, "status": "cancel_requested"}))
}

/// `RemoteDelegation.runStatus`: null when it cannot be read, so an unreachable machine reads as
/// no news.
pub async fn run_status(
    state: &SharedState,
    thread: &ThreadCaller,
    task: &Value,
) -> Option<String> {
    let remote = &task["remoteChild"];
    let run_id = remote.get("runId").filter(|run| !run.is_null())?;
    let there = follow_caller(&thread.thread_id, &thread.provider_instance_id);
    let read = read_there(state, &there, remote, json!({"limit": 1, "runLimit": 50}))
        .await
        .ok()?;
    listed_run(&read, run_id)
        .and_then(|run| str_field(run, "status"))
        .map(str::to_owned)
}

/// The link a task's answer shows for its thread there.
pub fn child_link(remote: &Value) -> String {
    access::thread_link(
        text(remote, "environmentId"),
        text(remote, "threadId"),
        str_field(remote, "title"),
    )
}

/// `RemoteDelegation.start`: follows every open remote task until it ends, including after a
/// restart, and a finished one again when a Stop here owes it a stop there.
pub fn start(state: &SharedState) {
    let mut updates = state.orchestrator.engine.subscribe();
    let watching = state.clone();
    tokio::spawn(async move {
        loop {
            match updates.recv().await {
                Ok(published) => {
                    let Published::Thread { thread_id, events } = &*published else {
                        continue;
                    };
                    for stored in events {
                        if stored.event.kind == "subagent.updated"
                            && stored.event.payload["remoteChild"]["stoppedThere"] == false
                        {
                            follow_one(&watching, thread_id, text(&stored.event.payload, "id"));
                        }
                    }
                }
                Err(RecvError::Lagged(_)) => follow_open(&watching).await,
                Err(RecvError::Closed) => return,
            }
        }
    });
    let state = state.clone();
    tokio::spawn(async move { follow_open(&state).await });
}

async fn follow_open(state: &SharedState) {
    match state.orchestrator.engine.read(open_remote_tasks).await {
        Ok(open) => {
            for (parent_id, task_id) in open {
                follow_one(state, &parent_id, &task_id);
            }
        }
        Err(error) => eprintln!("open remote tasks were not read: {error}"),
    }
}
