//! What the workflow engine asks of this server (`rust/node-worker/workflow-worker.ts`): the
//! `ThreadManagementService`, `ThreadLaunchService`, `ProjectService`, issue and pull request
//! calls T3's engine makes in process. An error is `{message}`; the engine words it as T3 does.

use rusqlite::OptionalExtension;
use serde_json::{Value, json};
use t3_protocol::rpc::Exit;

use crate::SharedState;
use crate::auth::Session;
use crate::mcp::tools::access;
use crate::mcp::tools::send::{WaitOptions, restart_continuation, wait_for_run};
use crate::orchestration::engine::CommitError;
use crate::orchestration::str_field;
use crate::rpc::Reply;

type Answer = Result<Value, Value>;

/// The RPCs the engine may call as itself (`WorkflowForge`).
const RPCS: &[&str] = &[
    "issues.list",
    "issues.detail",
    "issues.create",
    "issues.comment",
    "issues.setState",
    "pullRequests.list",
    "pullRequests.detail",
    "pullRequests.comment",
    "pullRequests.runAction",
];

fn error(message: impl Into<String>) -> Value {
    json!({"message": message.into()})
}

fn commit_error(cause: CommitError) -> Value {
    match cause {
        CommitError::Refused(refusal) => error(refusal.0),
        other => error(other.to_string()),
    }
}

fn storage(cause: rusqlite::Error) -> Value {
    error(cause.to_string())
}

fn text<'a>(args: &'a Value, key: &str) -> Result<&'a str, Value> {
    str_field(args, key).ok_or_else(|| error(format!("Missing {key}.")))
}

/// Boxed, since what it calls can lead back to the engine.
pub fn answer<'a>(
    state: &'a SharedState,
    method: &'a str,
    args: &'a Value,
) -> std::pin::Pin<Box<dyn Future<Output = Answer> + Send + 'a>> {
    Box::pin(answered(state, method, args))
}

async fn answered(state: &SharedState, method: &str, args: &Value) -> Answer {
    match method {
        "rpc" => rpc(state, args).await,
        "threads.shell" => shell(state, text(args, "threadId")?)
            .await
            .map(|shell| shell.unwrap_or(Value::Null)),
        "threads.launch" => launch(state, args).await,
        "threads.send" => send(state, args).await,
        "threads.wait" => wait(state, args).await,
        "threads.records" => records(state, args).await,
        "threads.interrupt" => interrupt(state, args).await,
        "threads.linkIssue" => link_issue(state, args).await,
        "projects.byId" => project(state, text(args, "projectId")?).await,
        "projects.byWorkspaceRoot" => project_at(state, text(args, "workspaceRoot")?).await,
        "peers.call" => peer_call(state, args).await,
        "providers" => {
            let settings = state.host.settings.get();
            Ok(json!(crate::server_config::read_providers(
                &state.config.caches_dir(),
                &settings
            )))
        }
        "issues.projectScope" => {
            crate::forge::issues::project_scope(state, text(args, "projectId")?, None, None)
                .await
                .map_err(tagged)
        }
        "issues.resolveUrl" => crate::forge::issues::resolve_url(
            state,
            text(args, "url")?,
            str_field(args, "projectId"),
        )
        .await
        .map_err(tagged),
        other => Err(error(format!("Unknown host call {other}."))),
    }
}

/// `PeerMcpClient.call` for a step in a linked environment. Its refusal is passed on whole.
async fn peer_call(state: &SharedState, args: &Value) -> Answer {
    let limit = |key: &str| text(&args["limits"], key).map(str::to_owned);
    crate::peer::client::call(
        state,
        crate::peer::client::Call {
            environment_id: text(args, "environmentId")?,
            tool: text(args, "tool")?,
            arguments: args["arguments"].clone(),
            limits: access::Limits {
                runtime_mode: limit("runtimeMode")?,
                interaction_mode: limit("interactionMode")?,
            },
            sender: None,
        },
    )
    .await
}

/// A tagged error's message, for a cause the engine only shows.
fn tagged(cause: Value) -> Value {
    error(
        str_field(&cause, "message")
            .or_else(|| str_field(&cause, "detail"))
            .unwrap_or("The request failed."),
    )
}

async fn rpc(state: &SharedState, args: &Value) -> Answer {
    let tag = text(args, "tag")?;
    if !RPCS.contains(&tag) {
        return Err(error(format!("The workflow engine may not call {tag}.")));
    }
    let session = Session {
        session_id: "workflow-engine".into(),
        subject: "workflow-engine".into(),
        scopes: crate::auth::administrative_scopes(),
        method: "internal".into(),
        expires_at_ms: i64::MAX,
        settings_client: Default::default(),
        rpc_client_id: 0,
        upload_route: Default::default(),
        proof_key: None,
    };
    let Reply::Exit(exit) = Box::pin(crate::rpc::dispatch(
        state,
        &session,
        tag,
        args["payload"].clone(),
    ))
    .await
    else {
        return Err(error(format!("{tag} did not answer once.")));
    };
    if let Exit::Success { value } = &exit {
        return Ok(json!({"_tag": "Success", "value": value}));
    }
    serde_json::to_value(&exit).map_err(|cause| error(cause.to_string()))
}

async fn shell(state: &SharedState, thread_id: &str) -> Result<Option<Value>, Value> {
    access::shell(state, thread_id).await.map_err(tagged)
}

/// `getProjectThreadRecords`' first check.
async fn live_thread(state: &SharedState, thread_id: &str) -> Result<Value, Value> {
    match shell(state, thread_id).await? {
        Some(shell) if shell["deletedAt"].is_null() => Ok(shell),
        _ => Err(error(format!("Thread {thread_id} was not found."))),
    }
}

async fn launch(state: &SharedState, args: &Value) -> Answer {
    let project_id = text(args, "projectId")?;
    if project(state, project_id).await?.is_null() {
        return Err(error("Project not found."));
    }
    let settings = crate::server_config::read_settings(&state.config.settings_path());
    let instance = str_field(&args["modelSelection"], "instanceId").unwrap_or_default();
    if !crate::server_config::project_instance_enabled(&settings, Some(project_id), instance) {
        return Err(error(format!(
            "Provider instance \"{instance}\" is disabled for project {project_id}."
        )));
    }
    let launch: t3_protocol::commands::ThreadLaunch =
        serde_json::from_value(args.clone()).map_err(|cause| error(cause.to_string()))?;
    let launched = state
        .orchestrator
        .launch(launch)
        .await
        .map_err(commit_error)?;
    let runs: Vec<Value> = launched.projection["runs"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|run| json!({"id": run["id"], "userMessageId": run["userMessageId"]}))
        .collect();
    Ok(json!({"threadId": launched.thread_id, "runs": runs}))
}

async fn rows(state: &SharedState, sql: &'static str, id: &str) -> Result<Vec<Value>, Value> {
    let id = id.to_owned();
    let payloads = state
        .read(move |connection| {
            connection
                .prepare(sql)?
                .query_map([id], |row| row.get::<_, String>(0))?
                .collect::<rusqlite::Result<Vec<_>>>()
        })
        .await
        .map_err(storage)?;
    payloads
        .iter()
        .map(|payload| serde_json::from_str(payload).map_err(|cause| error(cause.to_string())))
        .collect()
}

const RUNS: &str = "SELECT payload_json FROM orchestration_v2_projection_runs WHERE thread_id = ?1";

/// `sendToThread` with `mode: "queue"`, the only one the engine uses.
async fn send(state: &SharedState, args: &Value) -> Answer {
    let thread_id = text(args, "threadId")?;
    let target = live_thread(state, thread_id).await?;
    if !target["archivedAt"].is_null() {
        return Err(error(format!("Thread {thread_id} is archived.")));
    }
    let message = text(args, "text")?;
    let schema = args.get("outputSchema").filter(|schema| !schema.is_null());
    if let Some(problem) =
        schema.and_then(|schema| crate::orchestration::output::request_problem(schema, message, 0))
    {
        return Err(error(problem));
    }
    let message_id = text(args, "messageId")?;
    let mut command = json!({
        "type": "message.dispatch",
        "commandId": args["commandId"],
        "threadId": thread_id,
        "messageId": message_id,
        "text": message,
        "attachments": [],
        "dispatchMode": {"type": "queue_after_active"},
        "explicitQueue": true,
        "createdBy": args["createdBy"],
        "creationSource": args["creationSource"],
    });
    if let Some(schema) = schema {
        command["outputSchema"] = schema.clone();
    }
    state
        .orchestrator
        .dispatch_json(command)
        .await
        .map_err(commit_error)?;
    let run = rows(
        state,
        "SELECT r.payload_json FROM orchestration_v2_projection_runs r
         JOIN orchestration_v2_projection_messages m ON m.run_id = r.run_id
         WHERE m.message_id = ?1",
        message_id,
    )
    .await?
    .pop();
    run.map(|run| json!({"run": run})).ok_or_else(|| {
        error(format!(
            "Thread {thread_id} accepted message {message_id}, but its run was not projected."
        ))
    })
}

async fn wait(state: &SharedState, args: &Value) -> Answer {
    let thread_id = text(args, "threadId")?;
    live_thread(state, thread_id).await?;
    let waited = wait_for_run(
        state,
        thread_id,
        str_field(args, "runId"),
        &WaitOptions {
            until_output: args["untilOutput"] == true,
            until_delegated: false,
            timeout_ms: args["timeoutMs"].as_f64().unwrap_or(0.0).max(1.0) as u64,
        },
    )
    .await
    .map_err(tagged)?;
    Ok(json!({"run": waited.run, "timedOut": waited.timed_out}))
}

/// `getThreadRecords` for a turn's reply: its assistant messages, ending items and provider turns.
async fn records(state: &SharedState, args: &Value) -> Answer {
    let thread_id = text(args, "threadId")?;
    let filter = &args["filter"];
    let holds = |list: &Value, value: &Value| {
        list.as_array()
            .is_some_and(|list| !value.is_null() && list.contains(value))
    };
    let mut messages = rows(
        state,
        "SELECT payload_json FROM orchestration_v2_projection_messages
         WHERE thread_id = ?1 AND role = 'assistant' ORDER BY created_at, message_id",
        thread_id,
    )
    .await?;
    messages.retain(|message| holds(&filter["messageRunIds"], &message["runId"]));
    let mut items = rows(
        state,
        "SELECT payload_json FROM orchestration_v2_projection_turn_items
         WHERE run_id = ?1 ORDER BY ordinal, turn_item_id",
        str_field(filter, "turnItemRunId").unwrap_or_default(),
    )
    .await?;
    items.retain(|item| holds(&filter["turnItemTypes"], &item["type"]));
    let mut turns = rows(
        state,
        "SELECT payload_json FROM orchestration_v2_projection_provider_turns
         WHERE thread_id = ?1 ORDER BY ordinal, provider_turn_id",
        thread_id,
    )
    .await?;
    turns.retain(|turn| holds(&filter["providerTurnAttemptIds"], &turn["runAttemptId"]));
    Ok(json!({"messages": messages, "turnItems": items, "providerTurns": turns}))
}

/// `interruptThread`, following a restart of the run it names.
async fn interrupt(state: &SharedState, args: &Value) -> Answer {
    let thread_id = text(args, "threadId")?;
    live_thread(state, thread_id).await?;
    let runs = rows(state, RUNS, thread_id).await?;
    let active = |run: &Value| {
        matches!(
            str_field(run, "status"),
            Some("preparing" | "starting" | "running" | "waiting")
        )
    };
    let run = match str_field(args, "runId") {
        Some(run_id) => {
            let named = runs.iter().find(|run| run["id"] == run_id).ok_or_else(|| {
                error(format!(
                    "Run {run_id} does not belong to thread {thread_id}."
                ))
            })?;
            restart_continuation(&runs, named)
        }
        None => match runs
            .iter()
            .filter(|run| active(run))
            .max_by_key(|run| run["ordinal"].as_i64())
        {
            Some(run) => run,
            None => return Ok(json!({"type": "no_active_run"})),
        },
    };
    let mut command = json!({
        "type": "run.interrupt",
        "commandId": args["commandId"],
        "threadId": thread_id,
        "runId": run["id"],
        "reason": args["reason"],
    });
    if run["status"] == "queued" {
        command["type"] = json!("queued-run.cancel");
        if let Some(fields) = command.as_object_mut() {
            fields.shift_remove("reason");
        }
    } else if !active(run) {
        return Ok(json!({"type": "already_terminal"}));
    }
    state
        .orchestrator
        .dispatch_json(command)
        .await
        .map_err(commit_error)?;
    Ok(json!({"type": "interrupt_requested"}))
}

/// `ThreadIssueService.link`: linking a linked issue changes nothing.
async fn link_issue(state: &SharedState, args: &Value) -> Answer {
    let thread_id = text(args, "threadId")?;
    let thread = shell(state, thread_id).await?.unwrap_or(Value::Null);
    let reference = &args["ref"];
    let linked = thread["issues"].as_array().is_some_and(|links| {
        links.iter().any(|link| {
            ["tracker", "host", "scope", "key"].iter().all(|field| {
                let value = |of: &Value| {
                    str_field(of, field)
                        .unwrap_or_default()
                        .to_ascii_lowercase()
                };
                value(link) == value(reference)
            })
        })
    });
    if linked {
        return Ok(json!({"alreadyLinked": true}));
    }
    let mut command = json!({
        "type": "thread.issue.link",
        "commandId": format!("server:thread-issue-link:{thread_id}:{}", uuid::Uuid::new_v4()),
        "threadId": thread_id,
    });
    for field in ["tracker", "host", "scope", "key", "projectId"] {
        command[field] = reference[field].clone();
    }
    for field in ["url", "displayKey", "title", "source"] {
        command[field] = args[field].clone();
    }
    state
        .orchestrator
        .dispatch_json(command)
        .await
        .map_err(commit_error)?;
    Ok(json!({"alreadyLinked": false}))
}

/// A project as `ProjectService` returns it, or null when it is not there.
async fn project(state: &SharedState, project_id: &str) -> Answer {
    let id = project_id.to_owned();
    let row = state
        .read(move |connection| crate::orchestration::runtime::read_project_row(connection, &id))
        .await
        .map_err(storage)?;
    let Some(mut project) = row.filter(|project| project["deletedAt"].is_null()) else {
        return Ok(Value::Null);
    };
    project["id"] = json!(project_id);
    Ok(project)
}

async fn project_at(state: &SharedState, workspace_root: &str) -> Answer {
    let normalized = crate::workspace::paths::normalize_workspace_root(workspace_root, false)
        .map_err(|_| error("Project operation 'normalize-workspace' failed."))?;
    let found = state
        .read(move |connection| {
            connection
                .query_row(
                    "SELECT project_id FROM projection_projects
                     WHERE workspace_root = ?1 AND deleted_at IS NULL
                     ORDER BY created_at, project_id LIMIT 1",
                    [normalized],
                    |row| row.get::<_, String>(0),
                )
                .optional()
        })
        .await
        .map_err(storage)?;
    match found {
        Some(id) => project(state, &id).await,
        None => Ok(Value::Null),
    }
}

/// `clientSessionLabel`: how an answer names who gave it.
pub async fn client_label(state: &SharedState, session_id: &str) -> String {
    let id = session_id.to_owned();
    let client = state
        .read(move |connection| {
            connection
                .query_row(
                    "SELECT client_label, client_browser, client_os FROM auth_sessions
                     WHERE session_id = ?1",
                    [id],
                    |row| {
                        Ok((
                            row.get::<_, Option<String>>(0)?,
                            row.get::<_, Option<String>>(1)?,
                            row.get::<_, Option<String>>(2)?,
                        ))
                    },
                )
                .optional()
        })
        .await
        .ok()
        .flatten();
    let (label, browser, os) = client.unwrap_or_default();
    label.unwrap_or_else(|| {
        let parts: Vec<String> = [browser, os].into_iter().flatten().collect();
        if parts.is_empty() {
            "T3 Code client".into()
        } else {
            parts.join(" on ")
        }
    })
}
