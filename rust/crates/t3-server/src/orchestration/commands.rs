//! The command decider for the core turn flows (`apps/server/src/orchestration-v2/Orchestrator.ts`
//! and `ThreadLaunchService.ts`): launch a thread with its first turn, send a turn, answer an
//! approval or question, stop a run. Each decision reads the projections inside the commit's
//! write transaction and returns the events and effects Node commits for the same command.

use rusqlite::{Connection, OptionalExtension};
use serde_json::{Map, Value, json};
use std::collections::HashSet;
use t3_protocol::commands::{MessageDispatch, RuntimeRequestRespond, ThreadLaunch};

use super::engine::{Plan, Refusal, require};
use super::ids;
use super::sink::{Effect, Event, read_payload};
use super::str_field;
use crate::provider::LiveSessions;

pub const RUN_STOPPED_BY_USER: &str = "Stopped by user";
const WORKSPACE_PREPARATION_INPUT: &str = "Preparing workspace";

fn sql(error: rusqlite::Error) -> Refusal {
    Refusal(error.to_string())
}

/// The driver behind a provider instance: settings `providerInstances[id].driver`, else a
/// built-in instance named after its driver.
pub fn instance_driver(settings: &Map<String, Value>, instance_id: &str) -> String {
    settings
        .get("providerInstances")
        .and_then(|instances| instances.get(instance_id))
        .and_then(|instance| str_field(instance, "driver"))
        .unwrap_or(instance_id)
        .to_owned()
}

/// The checked-out branch of a workspace, or `None` outside a git repository.
pub fn git_branch(root: &str) -> Option<String> {
    let output = std::process::Command::new("git")
        .args(["-C", root, "symbolic-ref", "--short", "-q", "HEAD"])
        .output()
        .ok()?;
    let branch = String::from_utf8(output.stdout).ok()?.trim().to_owned();
    (output.status.success() && !branch.is_empty()).then_some(branch)
}

pub fn project_root(connection: &Connection, project_id: &str) -> Result<String, Refusal> {
    connection
        .query_row(
            "SELECT workspace_root FROM projection_projects
             WHERE project_id = ?1 AND deleted_at IS NULL",
            [project_id],
            |row| row.get(0),
        )
        .optional()
        .map_err(sql)?
        .ok_or_else(|| Refusal(format!("Project {project_id} was not found.")))
}

fn thread(connection: &Connection, thread_id: &str) -> Result<Value, Refusal> {
    let thread = require(
        connection,
        "orchestration_v2_projection_threads",
        "thread_id",
        thread_id,
        "Thread",
    )?;
    if thread.get("deletedAt").is_some_and(|d| !d.is_null()) {
        return Err(Refusal(format!("Thread {thread_id} was deleted.")));
    }
    Ok(thread)
}

/// `isActiveRun`: a run that still owns the provider turn (queued runs do not).
fn active_run(connection: &Connection, thread_id: &str) -> Result<Option<Value>, Refusal> {
    let text: Option<String> = connection
        .query_row(
            "SELECT payload_json FROM orchestration_v2_projection_runs
             WHERE thread_id = ?1 AND status IN ('preparing', 'starting', 'running', 'waiting')
             ORDER BY ordinal DESC LIMIT 1",
            [thread_id],
            |row| row.get(0),
        )
        .optional()
        .map_err(sql)?;
    text.map(|text| super::parse_payload(&text).map_err(sql))
        .transpose()
}

/// `holdRunAwaitingCapture`: the latest started run reads as `waiting` until its checkpoint
/// capture commits, so commands treat the thread as busy in that window.
pub(super) fn active_or_capturing_run(
    connection: &Connection,
    thread_id: &str,
) -> Result<Option<Value>, Refusal> {
    if let Some(run) = active_run(connection, thread_id)? {
        return Ok(Some(run));
    }
    let latest = super::mutations::runs(connection, thread_id)?
        .into_iter()
        .filter(|run| {
            let status = str_field(run, "status").unwrap_or_default();
            status != "queued"
                && !(status == "cancelled" && run.get("startedAt").is_none_or(Value::is_null))
        })
        .max_by_key(|run| run["ordinal"].as_i64());
    let Some(mut run) = latest else {
        return Ok(None);
    };
    if !awaits_capture(connection, &run)? {
        return Ok(None);
    }
    run["status"] = json!("waiting");
    run["completedAt"] = Value::Null;
    Ok(Some(run))
}

pub(super) fn queued_runs(connection: &Connection, thread_id: &str) -> Result<Vec<Value>, Refusal> {
    Ok(
        super::mutations::queued_in_delivery_order(connection, thread_id)?
            .into_iter()
            .map(|(run, _)| run)
            .collect(),
    )
}

pub(super) fn next_run_ordinal(connection: &Connection, thread_id: &str) -> Result<i64, Refusal> {
    connection
        .query_row(
            "SELECT COALESCE(MAX(ordinal), 0) + 1 FROM orchestration_v2_projection_runs
             WHERE thread_id = ?1",
            [thread_id],
            |row| row.get(0),
        )
        .map_err(sql)
}

/// The events every run start shares: run, attempt, root node, the user's message and its item.
pub(super) struct RunStart<'a> {
    pub thread_id: &'a str,
    pub instance_id: &'a str,
    pub model_selection: &'a Value,
    pub provider_thread_id: &'a str,
    pub ordinal: i64,
    pub message_id: &'a str,
    pub text: &'a str,
    pub attachments: Value,
    pub creation_source: &'a str,
    /// `user`, or `agent` for a message an agent queued through T3's tools.
    pub created_by: &'a str,
    pub status: &'a str,
    pub checkpoint_scope_id: Option<&'a str>,
    pub now: &'a str,
    /// The message's `OrchestrationMessageContext`, kept on the message and its turn item.
    pub context: Option<&'a Value>,
}

pub(super) struct RunIds {
    pub run: String,
    pub node: String,
}

impl RunStart<'_> {
    pub fn ids(&self) -> RunIds {
        let run = ids::run(self.thread_id, self.ordinal);
        RunIds {
            node: ids::root_node(&run),
            run,
        }
    }

    pub fn run_payload(&self, preparation: Option<&Value>) -> Value {
        let RunIds { run, node } = self.ids();
        let mut payload = json!({
            "id": run,
            "threadId": self.thread_id,
            "ordinal": self.ordinal,
            "providerInstanceId": self.instance_id,
            "modelSelection": self.model_selection,
            "providerThreadId": self.provider_thread_id,
            "userMessageId": self.message_id,
            "rootNodeId": node,
            "activeAttemptId": ids::attempt(&run, 1),
            "status": self.status,
            "queuePosition": null,
            "requestedAt": self.now,
            "startedAt": null,
            "completedAt": null,
            "checkpointId": null,
            "contextHandoffId": null,
        });
        if let Some(preparation) = preparation {
            payload["workspacePreparation"] = preparation.clone();
        }
        payload
    }

    pub fn events(&self, preparation: Option<&Value>) -> Vec<Event> {
        let RunIds { run, node } = self.ids();
        let at = self.now;
        let tag = |event: Event| {
            event
                .run(Some(&run))
                .node(Some(&node))
                .instance(Some(self.instance_id))
        };
        vec![
            tag(Event::new(
                self.thread_id,
                "run.created",
                at,
                self.run_payload(preparation),
            )),
            tag(Event::new(
                self.thread_id,
                "run-attempt.created",
                at,
                json!({
                    "id": ids::attempt(&run, 1),
                    "runId": run,
                    "attemptOrdinal": 1,
                    "rootNodeId": node,
                    "providerInstanceId": self.instance_id,
                    "providerThreadId": self.provider_thread_id,
                    "providerTurnId": null,
                    "reason": "initial",
                    "status": "pending",
                    "startedAt": null,
                    "completedAt": null,
                }),
            )),
            tag(Event::new(
                self.thread_id,
                "node.updated",
                at,
                json!({
                    "id": node,
                    "threadId": self.thread_id,
                    "runId": run,
                    "parentNodeId": null,
                    "rootNodeId": node,
                    "kind": "root_turn",
                    "status": "pending",
                    "countsForRun": true,
                    "providerThreadId": self.provider_thread_id,
                    "providerTurnId": null,
                    "nativeItemRef": null,
                    "runtimeRequestId": null,
                    "checkpointScopeId": self.checkpoint_scope_id,
                    "startedAt": null,
                    "completedAt": null,
                }),
            )),
        ]
    }

    pub fn message_events(&self) -> Vec<Event> {
        let RunIds { run, node } = self.ids();
        let at = self.now;
        let tag = |event: Event| {
            event
                .run(Some(&run))
                .node(Some(&node))
                .instance(Some(self.instance_id))
        };
        let mut events = vec![
            tag(Event::new(
                self.thread_id,
                "message.updated",
                at,
                json!({
                    "createdBy": self.created_by,
                    "creationSource": self.creation_source,
                    "id": self.message_id,
                    "threadId": self.thread_id,
                    "runId": run,
                    "nodeId": node,
                    "role": "user",
                    "text": self.text,
                    "attachments": self.attachments,
                    "streaming": false,
                    "createdAt": at,
                    "updatedAt": at,
                }),
            )),
            tag(Event::new(
                self.thread_id,
                "turn-item.updated",
                at,
                json!({
                    "id": ids::user_turn_item(self.message_id),
                    "threadId": self.thread_id,
                    "runId": run,
                    "nodeId": node,
                    "providerThreadId": self.provider_thread_id,
                    "providerTurnId": null,
                    "nativeItemRef": null,
                    "parentItemId": null,
                    "ordinal": 0,
                    "status": "completed",
                    "title": null,
                    "startedAt": at,
                    "completedAt": at,
                    "updatedAt": at,
                    "createdBy": self.created_by,
                    "creationSource": self.creation_source,
                    "type": "user_message",
                    "messageId": self.message_id,
                    "inputIntent": "turn_start",
                    "text": self.text,
                    "attachments": self.attachments,
                }),
            )),
        ];
        if let Some(context) = self.context {
            for event in &mut events {
                event.payload["context"] = context.clone();
            }
        }
        events
    }
}

/// `launchBranch`: a project-folder launch that names no branch records the folder's checkout.
pub fn launch_branch(strategy: &Value, root: &str) -> Value {
    match (str_field(strategy, "type"), str_field(strategy, "branch")) {
        (Some("root"), None) => json!(git_branch(root)),
        (_, branch) => json!(branch),
    }
}

/// The folder an `existing_worktree` launch binds at once; other strategies bind none yet.
pub fn strategy_worktree_path(strategy: &Value) -> Value {
    match str_field(strategy, "type") {
        Some("existing_worktree") => super::or_null(strategy, "worktreePath"),
        _ => Value::Null,
    }
}

fn workspace_item_id(driver: &str, run_id: &str) -> String {
    format!(
        "turn-item:provider:{driver}:native-item:{}",
        ids::enc(&format!("workspace-preparation:{run_id}"))
    )
}

/// A `defer_start` run's "Preparing workspace" item, running until the workspace is released.
pub fn workspace_preparation_item(
    driver: &str,
    run_id: &str,
    thread_id: &str,
    node_id: &str,
    provider_thread_id: &str,
    ordinal: i64,
    now: &str,
) -> Value {
    json!({
        "id": workspace_item_id(driver, run_id),
        "threadId": thread_id,
        "runId": run_id,
        "nodeId": node_id,
        "providerThreadId": provider_thread_id,
        "providerTurnId": null,
        "nativeItemRef": null,
        "parentItemId": null,
        "ordinal": ordinal,
        "status": "running",
        "title": WORKSPACE_PREPARATION_INPUT,
        "startedAt": now,
        "completedAt": null,
        "updatedAt": now,
        "type": "command_execution",
        "input": WORKSPACE_PREPARATION_INPUT,
    })
}

/// `thread.create` with an initial message, as `orchestration.launchThread` commits it first: the
/// thread, a visit, the reserved provider thread, and a run waiting for its workspace.
pub fn decide_launch(
    connection: &Connection,
    launch: &ThreadLaunch,
    thread_id: &str,
    message_id: &str,
    settings: &Map<String, Value>,
) -> Result<Plan, Refusal> {
    let root = project_root(connection, &launch.project_id)?;
    if read_payload(
        connection,
        "orchestration_v2_projection_threads",
        "thread_id",
        thread_id,
    )
    .map_err(sql)?
    .is_some()
    {
        return Err(Refusal(format!("Thread {thread_id} already exists.")));
    }
    let strategy = serde_json::to_value(&launch.workspace_strategy).map_err(json_error)?;
    let Some(initial) = launch.initial_message.as_ref() else {
        return decide_bare_launch(connection, launch, thread_id, &strategy, &root, settings);
    };
    let instance_id = launch.model_selection.instance_id.clone();
    let driver = instance_driver(settings, &instance_id);
    let creation_source = enum_text(&launch.creation_source).unwrap_or_else(|| "web".into());
    let model_selection = serde_json::to_value(&launch.model_selection).map_err(json_error)?;
    // An agent's launch (`t3_thread_launch`) records the agent and keeps its title as given.
    // The workflow engine's agent steps are the system's.
    let created_by = match launch.extra.get("createdBy").and_then(Value::as_str) {
        Some("agent") => "agent",
        Some("system") => "system",
        _ => "user",
    };
    let now = crate::time::now_iso();
    let mut thread = json!({
        "createdBy": created_by,
        "creationSource": creation_source,
        "id": thread_id,
        "projectId": launch.project_id,
        "title": launch.title,
        "providerInstanceId": instance_id,
        "modelSelection": model_selection,
        "runtimeMode": enum_text(&launch.runtime_mode),
        "interactionMode": enum_text(&launch.interaction_mode),
        "branch": launch_branch(&strategy, &root),
        "worktreePath": strategy_worktree_path(&strategy),
        "pullRequests": [],
        "activeProviderThreadId": null,
        "workflowRun": launch.extra.get("workflowRun"),
        "lineage": {"parentThreadId": null, "relationshipToParent": null, "rootThreadId": thread_id},
        "forkedFrom": null,
        "createdAt": now,
        "updatedAt": now,
        "archivedAt": null,
        "settledOverride": null,
        "settledAt": null,
        "snoozedUntil": null,
        "snoozedAt": null,
        "lastVisitedAt": null,
    });
    if thread["workflowRun"].is_null() {
        if let Some(fields) = thread.as_object_mut() {
            fields.shift_remove("workflowRun");
        }
    } else {
        thread["lineage"]["workflowStep"] = json!(true);
    }
    if launch.extra.get("titleRenamed") == Some(&json!(true)) {
        thread["titleRenamed"] = json!(true);
    }
    stamp_launch_origin(&mut thread, launch);
    thread["deletedAt"] = Value::Null;
    let mut events = vec![
        Event::new(thread_id, "thread.created", &now, thread.clone()).instance(Some(&instance_id)),
    ];
    let visited_at = crate::time::now_iso();
    // `dispatchMessage`'s read watermark, a millisecond early so a completion in the same
    // millisecond is unread; `/compact` and `/logout` set none.
    if !super::titles::is_maintenance(&initial.text, initial.attachments.len()) {
        let now_ms = crate::time::parse_iso(&visited_at).unwrap_or_default();
        thread["lastVisitedAt"] = json!(crate::time::format_iso(now_ms - 1));
        events.push(
            Event::new(
                thread_id,
                "thread.metadata-updated",
                &visited_at,
                thread.clone(),
            )
            .instance(Some(&instance_id)),
        );
    }
    // `generateTitle`: the first message seeds the title and asks the model for a better one.
    let mut effects = Vec::new();
    if launch.generate_title == Some(true) {
        let send = super::titles::Send {
            command_id: &launch.command_id,
            message_id,
            text: &initial.text,
            attachments: initial.attachments.len(),
            created_by_user: created_by == "user",
            title_seed: Some(&launch.title),
        };
        if let Some((event, effect)) =
            super::titles::initial_title(connection, &mut thread, thread_id, &send, &visited_at)?
        {
            events.push(event);
            effects.push(effect);
        }
    }
    let now = crate::time::now_iso();
    let run_id = ids::run(thread_id, 1);
    let provider_thread_id = ids::pending_provider_thread(&driver, &run_id);
    events.push(
        Event::new(
            thread_id,
            "provider-thread.updated",
            &now,
            json!({
                "id": provider_thread_id,
                "driver": driver,
                "providerInstanceId": instance_id,
                "providerSessionId": crate::provider::session_id_for(&driver, &instance_id, thread_id),
                "appThreadId": thread_id,
                "ownerNodeId": null,
                "nativeThreadRef": null,
                "nativeConversationHeadRef": null,
                "status": "not_loaded",
                "firstRunOrdinal": 1,
                "lastRunOrdinal": 1,
                "handoffIds": [],
                "forkedFrom": null,
                "createdAt": now,
                "updatedAt": now,
            }),
        )
        .driver(Some(&driver))
        .instance(Some(&instance_id)),
    );
    let start = RunStart {
        thread_id,
        instance_id: &instance_id,
        model_selection: &model_selection,
        provider_thread_id: &provider_thread_id,
        ordinal: 1,
        message_id,
        text: &initial.text,
        attachments: serde_json::to_value(&initial.attachments).map_err(json_error)?,
        creation_source: &creation_source,
        created_by,
        status: "preparing",
        checkpoint_scope_id: None,
        now: &now,
        context: initial.extra.get("context").filter(|c| c.is_object()),
    };
    let mut run_events = start.events(Some(&strategy));
    if let Some(schema) = initial.extra.get("outputSchema").filter(|s| s.is_object())
        && let Some(created) = run_events.iter_mut().find(|e| e.kind == "run.created")
    {
        created.payload["outputSchema"] = schema.clone();
        created.payload = canonical_run(created.payload.take());
    }
    events.extend(run_events);
    let mut message_events = start.message_events();
    stamp_user_message(&mut message_events, &initial.extra, false);
    events.extend(message_events);
    let node = ids::root_node(&run_id);
    events.push(
        Event::new(
            thread_id,
            "turn-item.updated",
            &now,
            workspace_preparation_item(
                &driver,
                &run_id,
                thread_id,
                &node,
                &provider_thread_id,
                0,
                &now,
            ),
        )
        .run(Some(&run_id))
        .node(Some(&node))
        .instance(Some(&instance_id)),
    );
    Ok(Plan { events, effects })
}

/// What a launch the server itself built carries: the caller's tools, the link it came through,
/// and its remote parent, which only linked work names.
fn stamp_launch_origin(thread: &mut Value, launch: &ThreadLaunch) {
    let given = |key: &str| launch.extra.get(key).filter(|value| !value.is_null());
    if let Some(overrides) = given("toolOverrides") {
        thread["toolOverrides"] = overrides.clone();
    }
    if let Some(origin) = given("linkOrigin") {
        thread["linkOrigin"] = origin.clone();
        if let Some(from) = given("delegatedFrom") {
            thread["delegatedFrom"] = from.clone();
        }
    }
}

/// `thread.create` without an `initialMessage`: the thread alone; its workspace step follows.
fn decide_bare_launch(
    connection: &Connection,
    launch: &ThreadLaunch,
    thread_id: &str,
    strategy: &Value,
    root: &str,
    settings: &Map<String, Value>,
) -> Result<Plan, Refusal> {
    let _ = settings;
    let instance_id = launch.model_selection.instance_id.clone();
    let created_by = match launch.extra.get("createdBy").and_then(Value::as_str) {
        Some("agent") => "agent",
        _ => "user",
    };
    let now = crate::time::now_iso();
    let mut thread = json!({
        "createdBy": created_by,
        "creationSource": enum_text(&launch.creation_source).unwrap_or_else(|| "web".into()),
        "id": thread_id,
        "projectId": launch.project_id,
        "title": launch.title,
        "providerInstanceId": instance_id,
        "modelSelection": serde_json::to_value(&launch.model_selection).map_err(json_error)?,
        "runtimeMode": enum_text(&launch.runtime_mode),
        "interactionMode": enum_text(&launch.interaction_mode),
        "branch": launch_branch(strategy, root),
        "worktreePath": strategy_worktree_path(strategy),
        "pullRequests": [],
        "activeProviderThreadId": null,
        "lineage": {"parentThreadId": null, "relationshipToParent": null, "rootThreadId": thread_id},
        "forkedFrom": null,
        "createdAt": now,
        "updatedAt": now,
        "archivedAt": null,
        "settledOverride": null,
        "settledAt": null,
        "snoozedUntil": null,
        "snoozedAt": null,
        "lastVisitedAt": null,
    });
    if launch.extra.get("titleRenamed") == Some(&json!(true)) {
        thread["titleRenamed"] = json!(true);
    }
    stamp_launch_origin(&mut thread, launch);
    thread["deletedAt"] = Value::Null;
    let mut events = vec![
        Event::new(
            thread_id,
            "thread.created",
            &now,
            super::mutations::canonical_thread(thread),
        )
        .instance(Some(&instance_id)),
    ];
    if let Some(imported) = launch.extra.get("importedNativeThread") {
        let driver = str_field(&imported["ref"], "driver").unwrap_or_default();
        let native_id = str_field(&imported["ref"], "nativeId").unwrap_or_default();
        let own_id = format!(
            "provider-thread:provider:{driver}:provider-instance:{}:native-thread:{}",
            ids::enc(&instance_id),
            ids::enc(native_id)
        );
        // A deleted thread keeps the provider threads its runs refer to.
        let is_retained = read_payload(
            connection,
            "orchestration_v2_projection_provider_threads",
            "provider_thread_id",
            &own_id,
        )
        .map_err(sql)?
        .is_some();
        let id = if is_retained {
            format!(
                "provider-thread:reimport:{}:{}",
                ids::enc(thread_id),
                ids::enc(&own_id)
            )
        } else {
            own_id
        };
        let row = json!({
            "id": id,
            "driver": driver,
            "providerInstanceId": instance_id,
            "providerSessionId": null,
            "appThreadId": thread_id,
            "ownerNodeId": null,
            "nativeThreadRef": imported["ref"],
            "nativeConversationHeadRef": null,
            "status": "not_loaded",
            "firstRunOrdinal": null,
            "lastRunOrdinal": null,
            "handoffIds": [],
            "forkedFrom": null,
            "contextUsage": null,
            "nativeMetadata": imported["metadata"],
            "createdAt": now,
            "updatedAt": now,
        });
        events.push(
            Event::new(
                thread_id,
                "provider-thread.updated",
                &now,
                canonical_provider_thread(row),
            )
            .driver(Some(driver))
            .instance(Some(&instance_id)),
        );
    }
    Ok(Plan {
        events,
        effects: Vec::new(),
    })
}

/// A bare launch's `:workspace` step: the thread records its branch and folder.
pub fn decide_bare_workspace(connection: &Connection, thread_id: &str) -> Result<Plan, Refusal> {
    let mut thread = thread(connection, thread_id)?;
    let now = crate::time::now_iso();
    thread["updatedAt"] = json!(now);
    let instance = str_field(&thread, "providerInstanceId").map(str::to_owned);
    Ok(Plan {
        events: vec![
            Event::new(thread_id, "thread.metadata-updated", &now, thread)
                .instance(instance.as_deref()),
        ],
        effects: Vec::new(),
    })
}

/// The launch's `:workspace` step (`thread.metadata.update` with the prepared branch and
/// folder): the thread records them and adopts its provider thread.
pub fn decide_workspace_ready(
    connection: &Connection,
    thread_id: &str,
    branch: Value,
    worktree_path: Value,
) -> Result<Plan, Refusal> {
    let mut thread = thread(connection, thread_id)?;
    let run = active_run(connection, thread_id)?
        .ok_or_else(|| Refusal("The launched run is no longer active.".into()))?;
    let now = crate::time::now_iso();
    thread["branch"] = branch;
    thread["worktreePath"] = worktree_path;
    thread["activeProviderThreadId"] = super::or_null(&run, "providerThreadId");
    thread["updatedAt"] = json!(now);
    let instance = str_field(&thread, "providerInstanceId").map(str::to_owned);
    Ok(Plan {
        events: vec![
            Event::new(thread_id, "thread.metadata-updated", &now, thread)
                .instance(instance.as_deref()),
        ],
        effects: Vec::new(),
    })
}

/// The launch's `:release` step (`prepared-run.release`): open the checkpoint scope, finish the
/// workspace item and queue the provider turn.
pub fn decide_release(
    connection: &Connection,
    thread_id: &str,
    release_command_id: &str,
    settings: &Map<String, Value>,
) -> Result<Plan, Refusal> {
    let thread = thread(connection, thread_id)?;
    let mut run = active_run(connection, thread_id)?
        .filter(|run| str_field(run, "status") == Some("preparing"))
        .ok_or_else(|| Refusal("No prepared run is waiting.".into()))?;
    let run_id = str_field(&run, "id").unwrap_or_default().to_owned();
    let node_id = ids::root_node(&run_id);
    let instance_id = str_field(&run, "providerInstanceId")
        .unwrap_or_default()
        .to_owned();
    let driver = instance_driver(settings, &instance_id);
    let provider_thread_id = super::or_null(&run, "providerThreadId");
    let root = project_root(
        connection,
        str_field(&thread, "projectId").unwrap_or_default(),
    )?;
    let cwd = str_field(&thread, "worktreePath").map_or(root, str::to_owned);
    let mut node = require(
        connection,
        "orchestration_v2_projection_nodes",
        "node_id",
        &node_id,
        "Node",
    )?;
    let item_id = workspace_item_id(&driver, &run_id);
    let mut item = require(
        connection,
        "orchestration_v2_projection_turn_items",
        "turn_item_id",
        &item_id,
        "Turn item",
    )?;
    let now = crate::time::now_iso();
    let scope_id = ids::root_scope(thread_id);
    node["checkpointScopeId"] = json!(scope_id);
    item["status"] = json!("completed");
    item["title"] = json!("Workspace ready");
    item["completedAt"] = json!(now);
    item["updatedAt"] = json!(now);
    item["output"] = json!("Workspace preparation completed.");
    item["exitCode"] = json!(0);
    run["status"] = json!("starting");
    let tag = |event: Event| {
        event
            .run(Some(&run_id))
            .node(Some(&node_id))
            .instance(Some(&instance_id))
    };
    let events = vec![
        tag(Event::new(
            thread_id,
            "checkpoint-scope.created",
            &now,
            json!({
                "id": scope_id,
                "threadId": thread_id,
                "runId": run_id,
                "nodeId": node_id,
                "parentScopeId": null,
                "providerThreadId": provider_thread_id,
                "kind": "root_run",
                "ordinalWithinParent": 0,
                "advancesAppRunCount": true,
                "cwd": cwd,
                "createdAt": now,
            }),
        )),
        tag(Event::new(thread_id, "node.updated", &now, node)),
        tag(Event::new(thread_id, "turn-item.updated", &now, item)),
        tag(Event::new(thread_id, "run.updated", &now, run)),
    ];
    Ok(Plan {
        events,
        effects: vec![Effect {
            id: format!("effect:{release_command_id}:provider-turn.start:{run_id}"),
            command_id: release_command_id.to_owned(),
            thread_id: thread_id.to_owned(),
            request: json!({"type": "provider-turn.start", "runId": run_id}),
        }],
    })
}

/// `preparedRunState`: a run still waiting for its workspace, with its attempt, root node and
/// preparation item.
struct PreparedRun {
    run: Value,
    attempt: Value,
    node: Value,
    item: Value,
    run_id: String,
    node_id: String,
    instance_id: String,
}

fn prepared_run(connection: &Connection, run_id: &str) -> Result<PreparedRun, Refusal> {
    let not_awaiting = || {
        Refusal(format!(
            "Run {run_id} is not awaiting workspace preparation."
        ))
    };
    let run = read_payload(
        connection,
        "orchestration_v2_projection_runs",
        "run_id",
        run_id,
    )
    .map_err(sql)?
    .filter(|run| str_field(run, "status") == Some("preparing"))
    .ok_or_else(not_awaiting)?;
    let read = |table: &str, key: &str, id: &str| {
        read_payload(connection, table, key, id)
            .map_err(sql)?
            .ok_or_else(not_awaiting)
    };
    let attempt = read(
        "orchestration_v2_projection_run_attempts",
        "attempt_id",
        str_field(&run, "activeAttemptId").unwrap_or_default(),
    )?;
    let node_id = str_field(&run, "rootNodeId").unwrap_or_default().to_owned();
    let node = read("orchestration_v2_projection_nodes", "node_id", &node_id)?;
    let text: Option<String> = connection
        .query_row(
            "SELECT payload_json FROM orchestration_v2_projection_turn_items
             WHERE run_id = ?1 AND json_extract(payload_json, '$.type') = 'command_execution'
               AND json_extract(payload_json, '$.input') = ?2
             ORDER BY ordinal LIMIT 1",
            [run_id, WORKSPACE_PREPARATION_INPUT],
            |row| row.get(0),
        )
        .optional()
        .map_err(sql)?;
    let item = text
        .map(|text| super::parse_payload(&text).map_err(sql))
        .transpose()?
        .ok_or_else(not_awaiting)?;
    Ok(PreparedRun {
        run_id: run_id.to_owned(),
        instance_id: str_field(&run, "providerInstanceId")
            .unwrap_or_default()
            .to_owned(),
        run,
        attempt,
        node,
        item,
        node_id,
    })
}

impl PreparedRun {
    fn tag(&self, event: Event) -> Event {
        event
            .run(Some(&self.run_id))
            .node(Some(&self.node_id))
            .instance(Some(&self.instance_id))
    }
}

/// `prepared-run.progress`: the preparation item names the phase it reached.
pub fn decide_prepared_progress(
    connection: &Connection,
    thread_id: &str,
    run_id: &str,
    phase: &str,
) -> Result<Plan, Refusal> {
    let mut state = prepared_run(connection, run_id)?;
    let now = crate::time::now_iso();
    state.item["title"] = json!(if phase == "worktree" {
        "Preparing worktree"
    } else {
        "Starting setup script"
    });
    state.item["updatedAt"] = json!(now);
    Ok(Plan {
        events: vec![state.tag(Event::new(
            thread_id,
            "turn-item.updated",
            &now,
            state.item.clone(),
        ))],
        effects: Vec::new(),
    })
}

/// `prepared-run.fail`: the run, its attempt and root node fail with the preparation's failure.
pub fn decide_prepared_fail(
    connection: &Connection,
    thread_id: &str,
    run_id: &str,
    failure: &Value,
    settings: &Map<String, Value>,
) -> Result<Plan, Refusal> {
    let mut state = prepared_run(connection, run_id)?;
    let driver = instance_driver(settings, &state.instance_id);
    let now = crate::time::now_iso();
    state.attempt["status"] = json!("failed");
    state.attempt["completedAt"] = json!(now);
    state.node["status"] = json!("failed");
    state.node["completedAt"] = json!(now);
    state.item["status"] = json!("failed");
    state.item["title"] = json!("Workspace preparation failed");
    state.item["output"] = failure["message"].clone();
    state.item["exitCode"] = json!(1);
    state.item["completedAt"] = json!(now);
    state.item["updatedAt"] = json!(now);
    let mut failure = failure.clone();
    failure["code"] = json!("workspace_preparation_failed");
    let error_item = json!({
        "id": ids::provider_turn_item(&driver, &format!("workspace-preparation-failure:{run_id}")),
        "threadId": thread_id,
        "runId": run_id,
        "nodeId": state.node_id,
        "providerThreadId": super::or_null(&state.run, "providerThreadId"),
        "providerTurnId": null,
        "nativeItemRef": null,
        "parentItemId": null,
        "ordinal": next_turn_item_ordinal(connection, thread_id)?,
        "status": "failed",
        "title": "Workspace preparation failed",
        "startedAt": now,
        "completedAt": now,
        "updatedAt": now,
        "type": "error",
        "failure": failure,
    });
    state.run["status"] = json!("failed");
    state.run["completedAt"] = json!(now);
    let events = vec![
        state.tag(Event::new(
            thread_id,
            "run-attempt.updated",
            &now,
            state.attempt.clone(),
        )),
        state.tag(Event::new(
            thread_id,
            "node.updated",
            &now,
            state.node.clone(),
        )),
        state.tag(Event::new(
            thread_id,
            "turn-item.updated",
            &now,
            state.item.clone(),
        )),
        state.tag(Event::new(thread_id, "turn-item.updated", &now, error_item)),
        state.tag(Event::new(
            thread_id,
            "run.updated",
            &now,
            state.run.clone(),
        )),
    ];
    Ok(Plan {
        events,
        effects: Vec::new(),
    })
}

/// `prepared-run.retry`: a run whose workspace preparation failed, or was stopped before its
/// worktree was ready, prepares again.
pub fn decide_prepared_retry(
    connection: &Connection,
    thread_id: &str,
    run_id: &str,
) -> Result<Plan, Refusal> {
    let nothing = || {
        Refusal(format!(
            "Run {run_id} has no workspace preparation to retry."
        ))
    };
    let thread = thread(connection, thread_id).map_err(|_| nothing())?;
    super::thread_move::refuse_moved(&thread)?;
    let mut run = read_payload(
        connection,
        "orchestration_v2_projection_runs",
        "run_id",
        run_id,
    )
    .map_err(sql)?
    .ok_or_else(nothing)?;
    let status = str_field(&run, "status").unwrap_or_default().to_owned();
    if !matches!(status.as_str(), "failed" | "interrupted") {
        return Err(nothing());
    }
    let read = |table: &str, key: &str, id: &str| {
        read_payload(connection, table, key, id)
            .map_err(sql)?
            .ok_or_else(nothing)
    };
    let mut attempt = read(
        "orchestration_v2_projection_run_attempts",
        "attempt_id",
        str_field(&run, "activeAttemptId").unwrap_or_default(),
    )?;
    let node_id = str_field(&run, "rootNodeId").unwrap_or_default().to_owned();
    let mut node = read("orchestration_v2_projection_nodes", "node_id", &node_id)?;
    let mut statement = connection
        .prepare(
            "SELECT payload_json FROM orchestration_v2_projection_turn_items
             WHERE run_id = ?1 AND json_extract(payload_json, '$.type') IN
               ('command_execution', 'error', 'run_interrupt_request', 'run_interrupt_result')
             ORDER BY ordinal",
        )
        .map_err(sql)?;
    let items: Vec<Value> = statement
        .query_map([run_id], |row| row.get::<_, String>(0))
        .map_err(sql)?
        .filter_map(Result::ok)
        .filter_map(|text| super::parse_payload(&text).ok())
        .collect();
    let preparation = items
        .iter()
        .find(|item| {
            item["type"] == "command_execution" && item["input"] == WORKSPACE_PREPARATION_INPUT
        })
        .cloned()
        .ok_or_else(nothing)?;
    let failure_id = items
        .iter()
        .find(|item| {
            item["type"] == "error"
                && item["status"] == "failed"
                && item["failure"]["code"] == "workspace_preparation_failed"
        })
        .map(|item| item["id"].clone());
    let interrupted = status == "interrupted";
    let retryable = match run.get("workspacePreparation") {
        None | Some(Value::Null) => false,
        Some(preparation_strategy) if interrupted => {
            preparation_strategy["type"] == "worktree"
                && run["startedAt"].is_null()
                && preparation["status"] == "interrupted"
        }
        Some(_) => failure_id.is_some(),
    };
    if !retryable || !thread["archivedAt"].is_null() {
        return Err(nothing());
    }
    let runs = super::mutations::runs(connection, thread_id)?;
    if runs.iter().any(|other| {
        str_field(other, "id") != Some(run_id)
            && matches!(
                str_field(other, "status"),
                Some("preparing" | "starting" | "running" | "waiting")
            )
    }) {
        return Err(Refusal("Another run is active on this thread.".into()));
    }
    let now = crate::time::now_iso();
    let instance = str_field(&run, "providerInstanceId").map(str::to_owned);
    let tag = |event: Event| {
        event
            .run(Some(run_id))
            .node(Some(&node_id))
            .instance(instance.as_deref())
    };
    let mut events = Vec::new();
    // Retry reuses the run, so an earlier Stop must stop applying to it.
    for item in &items {
        let stop_item = matches!(
            item["type"].as_str(),
            Some("run_interrupt_request" | "run_interrupt_result")
        );
        if Some(&item["id"]) != failure_id.as_ref() && !(interrupted && stop_item) {
            continue;
        }
        let mut item = item.clone();
        item["status"] = json!("cancelled");
        item["updatedAt"] = json!(now);
        events.push(tag(Event::new(thread_id, "turn-item.updated", &now, item)));
    }
    let mut preparation = preparation;
    if let Some(fields) = preparation.as_object_mut() {
        for key in ["output", "exitCode", "outputIndicatesFailure"] {
            fields.remove(key);
        }
    }
    preparation["status"] = json!("running");
    preparation["title"] = json!(WORKSPACE_PREPARATION_INPUT);
    preparation["completedAt"] = Value::Null;
    preparation["updatedAt"] = json!(now);
    events.push(tag(Event::new(
        thread_id,
        "turn-item.updated",
        &now,
        preparation,
    )));
    attempt["status"] = json!("pending");
    attempt["completedAt"] = Value::Null;
    events.push(tag(Event::new(
        thread_id,
        "run-attempt.updated",
        &now,
        attempt,
    )));
    node["status"] = json!("pending");
    node["completedAt"] = Value::Null;
    events.push(tag(Event::new(thread_id, "node.updated", &now, node)));
    run["status"] = json!("preparing");
    run["completedAt"] = Value::Null;
    events.push(tag(Event::new(thread_id, "run.updated", &now, run)));
    // Messages held by this preparation follow the run again; a later run's hold stays.
    if latest_executed_run(&runs).and_then(|run| str_field(run, "id")) == Some(run_id) {
        for queued in &runs {
            if str_field(queued, "status") != Some("queued") || queued["queueHeld"] != json!(true) {
                continue;
            }
            let mut queued = queued.clone();
            queued["queueHeld"] = json!(false);
            let queued_id = str_field(&queued, "id").unwrap_or_default().to_owned();
            let queued_instance = str_field(&queued, "providerInstanceId").map(str::to_owned);
            events.push(
                Event::new(thread_id, "run.updated", &now, queued)
                    .run(Some(&queued_id))
                    .instance(queued_instance.as_deref()),
            );
        }
    }
    Ok(Plan {
        events,
        effects: Vec::new(),
    })
}

/// `message.dispatch` that starts a turn on an idle thread.
/// Who a message is from: clients' sends are the user's (the RPC layer says so); a message an
/// agent queued through T3's tools is the agent's.
pub(super) fn message_actor(command: &MessageDispatch) -> &'static str {
    match command.created_by {
        t3_protocol::common::Actor::Agent => "agent",
        t3_protocol::common::Actor::System => "system",
        t3_protocol::common::Actor::User => "user",
    }
}

/// The first send to a thread made without a message: a fresh provider thread and a run that
/// starts at once, as `thread.create` with an `initialMessage` would have made them.
fn decide_first_dispatch(
    connection: &Connection,
    command: &MessageDispatch,
    thread: &Value,
    settings: &Map<String, Value>,
) -> Result<Plan, Refusal> {
    let mut value = serde_json::to_value(command).map_err(json_error)?;
    value["createdBy"] = json!(message_actor(command));
    if value.get("modelSelection").is_none_or(Value::is_null) {
        value["modelSelection"] = thread["modelSelection"].clone();
    }
    let instance = str_field(&value["modelSelection"], "instanceId")
        .unwrap_or_default()
        .to_owned();
    let driver = instance_driver(settings, &instance);
    let mut events = Vec::new();
    let mut effects = Vec::new();
    super::delegation::first_child_run(
        connection,
        thread,
        &value,
        &super::delegation::FirstRun {
            command_id: &command.command_id,
            message_id: &command.message_id,
            text: &command.text,
            driver: &driver,
            instance: &instance,
            message: &value,
        },
        &mut events,
        &mut effects,
    )?;
    Ok(Plan { events, effects })
}

/// The result schema a send asks for, refused when the message cannot carry it.
fn output_schema(command: &MessageDispatch) -> Result<Option<Value>, Refusal> {
    let Some(schema) = command.extra.get("outputSchema").filter(|s| s.is_object()) else {
        return Ok(None);
    };
    match super::output::request_problem(schema, &command.text, command.attachments.len()) {
        Some(problem) => Err(Refusal(problem)),
        None => Ok(Some(schema.clone())),
    }
}

/// `projectionStore.hasRunInterruptRequest`: a Stop reached the run.
pub(super) fn run_interrupted(
    connection: &Connection,
    thread_id: &str,
    run_id: &str,
) -> Result<bool, Refusal> {
    connection
        .query_row(
            "SELECT EXISTS (SELECT 1 FROM orchestration_v2_projection_turn_items
               WHERE thread_id = ?1 AND run_id = ?2 AND type = 'run_interrupt_request')",
            [thread_id, run_id],
            |row| row.get(0),
        )
        .map_err(sql)
}

/// A Stop that the provider carried out ended the run.
pub(super) fn run_stopped(
    connection: &Connection,
    thread_id: &str,
    run_id: &str,
) -> Result<bool, Refusal> {
    connection
        .query_row(
            "SELECT EXISTS (SELECT 1 FROM orchestration_v2_projection_turn_items
               WHERE thread_id = ?1 AND run_id = ?2 AND type = 'run_interrupt_request'
                 AND status = 'completed')",
            [thread_id, run_id],
            |row| row.get(0),
        )
        .map_err(sql)
}

/// `awaitsCheckpointCapture`: a completed run whose checkpoint is still being captured.
pub(super) fn awaits_capture(connection: &Connection, run: &Value) -> Result<bool, Refusal> {
    if str_field(run, "status") != Some("completed")
        || run.get("checkpointId").is_some_and(|c| !c.is_null())
    {
        return Ok(false);
    }
    connection
        .query_row(
            "SELECT EXISTS (SELECT 1 FROM orchestration_v2_effect_outbox
             WHERE effect_id = ?1 AND status IN ('pending', 'running'))",
            [format!(
                "effect:checkpoint.capture:{}",
                str_field(run, "id").unwrap_or_default()
            )],
            |row| row.get(0),
        )
        .map_err(sql)
}

/// The run a continuation continues (restart, then usage limit, then manual).
fn continued_run_id(command: &MessageDispatch) -> Option<&str> {
    [
        "restartContinuationOfRunId",
        "usageLimitContinuationOfRunId",
        "manualContinuationOfRunId",
    ]
    .iter()
    .find_map(|key| command.extra.get(*key).and_then(Value::as_str))
}

/// A run that continues one cut short still owes that run's result.
fn continued_output_schema(
    connection: &Connection,
    command: &MessageDispatch,
) -> Result<Option<Value>, Refusal> {
    let Some(run_id) = continued_run_id(command) else {
        return Ok(None);
    };
    let run = read_payload(
        connection,
        "orchestration_v2_projection_runs",
        "run_id",
        run_id,
    )
    .map_err(sql)?;
    Ok(run
        .and_then(|run| run.get("outputSchema").cloned())
        .filter(Value::is_object))
}

/// What a dispatched run carries from its command beside its own fields: when its work started,
/// the run it continues and the output it is asked for.
pub(super) fn stamp_run(
    connection: &Connection,
    command: &MessageDispatch,
    creation_source: &str,
    run: &mut Value,
) -> Result<(), Refusal> {
    let thread_id = command.thread_id.as_str();
    let trigger = json!({
        "createdBy": message_actor(command),
        "creationSource": creation_source,
        "senderThreadId": command.extra.get("senderThreadId"),
        // A resume's notice is T3's own; the person who asked for it starts new work.
        "notification": command.extra.get("notification")
            .filter(|_| !command.extra.contains_key("manualContinuationOfRunId")),
        "delegatedCompletion": command.extra.get("delegatedCompletion"),
    });
    if let Some(started) = super::delivery::wake_work_started_at(
        connection,
        thread_id,
        &trigger,
        command.extra.contains_key("restartContinuationOfRunId"),
        "immediate",
    )? {
        run["workStartedAt"] = started;
    }
    stamp_continuation(connection, thread_id, command, run)?;
    if let Some(schema) = output_schema(command)?.or(continued_output_schema(connection, command)?)
    {
        run["outputSchema"] = schema;
    }
    *run = canonical_run(run.take());
    Ok(())
}

/// A background result or notification in the message that starts its turn.
pub(super) fn stamp_notice(
    connection: &Connection,
    command: &MessageDispatch,
    message_events: &mut [Event],
) -> Result<(), Refusal> {
    let thread_id = command.thread_id.as_str();
    if let Some(completion) = delegated_completion(command) {
        let text = super::delivery::wake_message_text(connection, thread_id, completion)?;
        let tasks = super::delegation::subagents(connection, thread_id)?;
        let mut message = Value::Null;
        for event in message_events.iter_mut() {
            event.payload["text"] = json!(text);
            if event.kind == "message.updated" {
                event.payload["delegatedCompletion"] = completion.clone();
                event.payload = super::delegation::canonical_message(event.payload.take());
                message = event.payload.clone();
            } else {
                event.payload =
                    super::notification::turn_item(event.payload.take(), &message, &tasks);
            }
        }
    } else if let Some(notification) = command.extra.get("notification").filter(|n| n.is_object()) {
        let message = json!({"notification": notification});
        for event in message_events.iter_mut() {
            if event.kind == "message.updated" {
                event.payload["notification"] = notification.clone();
                event.payload = super::delegation::canonical_message(event.payload.take());
            } else {
                event.payload = super::notification::turn_item(event.payload.take(), &message, &[]);
            }
        }
    }
    Ok(())
}

/// The run's continuation links, and the delegated task a restart continuation carries on.
fn stamp_continuation(
    connection: &Connection,
    thread_id: &str,
    command: &MessageDispatch,
    run: &mut Value,
) -> Result<(), Refusal> {
    let mut stamped = false;
    for key in [
        "sourcePlanRef",
        "restartContinuationOfRunId",
        "manualContinuationOfRunId",
        "usageLimitContinuationOfRunId",
    ] {
        if let Some(value) = command.extra.get(key).filter(|v| !v.is_null()) {
            run[key] = value.clone();
            stamped = true;
        }
    }
    if let Some(source) = command
        .extra
        .get("restartContinuationOfRunId")
        .and_then(Value::as_str)
        && let Some(task) = read_payload(
            connection,
            "orchestration_v2_projection_runs",
            "run_id",
            source,
        )
        .map_err(sql)?
        .filter(|run| str_field(run, "threadId") == Some(thread_id))
        .and_then(|run| {
            run.get("delegatedTaskId")
                .filter(|t| t.is_string())
                .cloned()
        })
    {
        run["delegatedTaskId"] = task;
        stamped = true;
    }
    if stamped {
        *run = canonical_run(run.take());
    }
    Ok(())
}

/// A completion wake's `delegatedCompletion` (`MessageDispatch.delegatedCompletion`).
fn delegated_completion(command: &MessageDispatch) -> Option<&Value> {
    command
        .extra
        .get("delegatedCompletion")
        .filter(|completion| completion.is_object())
}

/// A user message item's optional fields after `messageId`, in `OrchestrationV2TurnItem` order.
const USER_ITEM_TAIL: &[&str] = &[
    "scheduledTaskId",
    "senderThreadId",
    "linkedSender",
    "idleCompaction",
    "workflowScript",
    "freshContext",
];

/// A `user_message` turn item in schema order, as Node's event encode writes it.
pub(super) fn canonical_user_item(item: Value) -> Value {
    let Value::Object(mut fields) = item else {
        return item;
    };
    if fields.get("type") != Some(&json!("user_message")) {
        return Value::Object(fields);
    }
    let mut tail = Map::new();
    for key in USER_ITEM_TAIL {
        if let Some(value) = fields.remove(*key) {
            tail.insert((*key).to_owned(), value);
        }
    }
    let mut out = Map::new();
    for (key, value) in fields {
        let after = key == "messageId";
        out.insert(key, value);
        if after {
            out.append(&mut tail);
        }
    }
    out.append(&mut tail);
    Value::Object(out)
}

/// Who sent a message (a schedule, a thread here or one in a linked environment) and a
/// fresh-context start, on the message and its item. `command` holds the message's own fields.
pub(super) fn stamp_user_message(events: &mut [Event], command: &Map<String, Value>, fresh: bool) {
    let origins: Vec<(&str, &Value)> = [
        ("scheduledTaskId", Value::is_string as fn(&Value) -> bool),
        ("senderThreadId", Value::is_string),
        ("linkedSender", Value::is_object),
        ("idleCompaction", Value::is_string),
    ]
    .into_iter()
    .filter_map(|(key, is_given)| Some((key, command.get(key).filter(|value| is_given(value))?)))
    .collect();
    for event in events {
        let is_message = event.kind == "message.updated";
        if !is_message
            && !(event.kind == "turn-item.updated" && event.payload["type"] == "user_message")
        {
            continue;
        }
        for (key, value) in &origins {
            event.payload[*key] = (*value).clone();
        }
        if is_message {
            event.payload = super::delegation::canonical_message(event.payload.take());
        } else {
            if fresh {
                event.payload["freshContext"] = json!(true);
            }
            event.payload = canonical_user_item(event.payload.take());
        }
    }
}

pub(super) const FRESH_CONTEXT_DETACH_REASON: &str = "Started a fresh session.";

/// The sessions a fresh start ends: the old conversation's own process, and another provider's
/// when the message also switches (`sessionsReleasedByFreshContext`, `releasableSessions`).
fn fresh_context_detaches(
    connection: &Connection,
    command: &MessageDispatch,
    thread: &Value,
    selection: &Value,
    settings: &Map<String, Value>,
    busy_sessions: &[String],
    now: &str,
) -> Result<(Vec<Event>, Vec<Effect>), Refusal> {
    use super::queued_start::{is_live, plan_switch, thread_sessions};
    let thread_id = command.thread_id.as_str();
    let command_id = command.command_id.as_str();
    let candidates = super::switch::provider_threads(connection, thread_id)?;
    let sessions = thread_sessions(connection, thread_id)?;
    let active = candidates
        .iter()
        .find(|candidate| candidate["id"] == thread["activeProviderThreadId"]);
    let switched = active.filter(|active| active["providerInstanceId"] != selection["instanceId"]);
    let released = match switched {
        Some(active) => {
            let mut current = thread["modelSelection"].clone();
            current["instanceId"] = active["providerInstanceId"].clone();
            plan_switch(
                settings,
                thread,
                &current,
                selection,
                &sessions,
                &candidates,
            )?
            .release
        }
        None => Vec::new(),
    };
    let mut events = Vec::new();
    let mut effects = Vec::new();
    for session in sessions.iter().filter(|session| is_live(session)) {
        let id = str_field(session, "id").unwrap_or_default();
        let ends_conversation = active
            .is_some_and(|active| str_field(active, "providerSessionId") == Some(id))
            && session["capabilities"]["sessions"]["supportsMultipleProviderThreadsPerSession"]
                != json!(true);
        if !ends_conversation && !released.iter().any(|known| known == id) {
            continue;
        }
        if busy_sessions.iter().any(|busy| busy == id) {
            // A schedule has nobody to wait or press Stop, so the busy session stays up.
            if command
                .extra
                .get("scheduledTaskId")
                .is_some_and(Value::is_string)
            {
                continue;
            }
            return Err(Refusal(
                "The current session is still running background agents or commands, and a fresh session would end them. Wait for them to finish, or press Stop, then send the message again.".into(),
            ));
        }
        events.push(
            Event::new(
                thread_id,
                "provider-session.detached",
                now,
                json!({"providerSessionId": id, "detachedAt": now, "reason": FRESH_CONTEXT_DETACH_REASON}),
            )
            .driver(str_field(session, "driver"))
            .instance(str_field(session, "providerInstanceId")),
        );
        effects.push(Effect {
            id: format!("effect:{command_id}:provider-session.detach:{id}"),
            command_id: command_id.to_owned(),
            thread_id: thread_id.to_owned(),
            request: json!({
                "type": "provider-session.detach",
                "providerSessionId": id,
                "detail": FRESH_CONTEXT_DETACH_REASON,
            }),
        });
    }
    Ok((events, effects))
}

pub fn decide_message_dispatch(
    connection: &Connection,
    command: &MessageDispatch,
    live_sessions: &LiveSessions,
    settings: &Map<String, Value>,
) -> Result<Plan, Refusal> {
    let thread_id = command.thread_id.as_str();
    super::thread_move::refuse_moved(&thread(connection, thread_id)?)?;
    if let Some(source) = command
        .extra
        .get("restartContinuationOfRunId")
        .and_then(Value::as_str)
    {
        let current = require(
            connection,
            "orchestration_v2_projection_threads",
            "thread_id",
            thread_id,
            "Thread",
        )?;
        if super::restart::stale_continuation(connection, &current, source).map_err(sql)?
            || run_interrupted(connection, thread_id, source)?
        {
            // Stale automatic deliveries get an accepted receipt without changing work.
            let now = crate::time::now_iso();
            return Ok(Plan {
                events: vec![Event::new(
                    thread_id,
                    "thread.metadata-updated",
                    &now,
                    super::mutations::canonical_thread(current),
                )],
                effects: Vec::new(),
            });
        }
    }
    let resume = super::manual_resume::without_text(command);
    let command = resume.as_ref().unwrap_or(command);
    let extra = |key: &str| command.extra.get(key).and_then(Value::as_str);
    if let Some(source) = extra("manualContinuationOfRunId") {
        super::limit_recovery::check_manual(
            connection,
            thread_id,
            source,
            matches!(
                command.dispatch_mode,
                t3_protocol::commands::DispatchMode::StartImmediately
            ),
        )?;
    }
    if let Some(source) = extra("usageLimitContinuationOfRunId")
        && let Some(event) = super::limit_recovery::stale_resume(
            connection,
            thread_id,
            &command.command_id,
            source,
            extra("usageLimitRecoveryRequestId"),
        )?
    {
        return Ok(Plan {
            events: vec![event],
            effects: Vec::new(),
        });
    }
    if extra("idleCompaction") == Some("beforeCacheExpires")
        && let Some(event) = super::idle_compaction::refuse_busy(connection, thread_id)?
    {
        return Ok(Plan {
            events: vec![event],
            effects: Vec::new(),
        });
    }
    let thread = thread(connection, thread_id)?;
    super::pr_watch::refuse_native_subagent(&thread)?;
    let dispatchable;
    let command = match delegated_completion(command) {
        Some(completion) => {
            let mut wake = command.clone();
            let completion = super::delivery::dispatchable(connection, command, completion)?;
            wake.extra.insert("delegatedCompletion".into(), completion);
            dispatchable = wake;
            &dispatchable
        }
        None => command,
    };
    if let Some(target) = super::steer::wake_target(connection, command, live_sessions)? {
        return decide_steer(connection, command, &target, false, live_sessions, settings);
    }
    if let Some(run) = active_or_capturing_run(connection, thread_id)? {
        return match super::steer::route(connection, command, &run, settings)? {
            super::steer::Route::Queue {
                steer_when_ready,
                stop,
            } => decide_queue_message(
                connection,
                command,
                &run,
                steer_when_ready.as_deref(),
                stop,
                settings,
            ),
            super::steer::Route::Steer {
                target,
                force_restart,
            } => {
                let selection = match &command.model_selection {
                    Some(selection) => serde_json::to_value(selection).map_err(json_error)?,
                    None => super::or_null(&thread, "modelSelection"),
                };
                super::goal_command::ensure_supported(
                    settings,
                    str_field(&selection, "instanceId").unwrap_or_default(),
                    &command.text,
                    command.attachments.len(),
                )?;
                decide_steer(
                    connection,
                    command,
                    &target,
                    force_restart,
                    live_sessions,
                    settings,
                )
            }
        };
    }
    if let Some(target) = super::steer::ended_target(connection, command, &thread, settings)? {
        // Refuses it, and says why.
        return decide_steer(connection, command, &target, false, live_sessions, settings);
    }
    // A steer whose run already ended still keeps its place in the queue.
    if let Some(source) = command
        .extra
        .get("steerFollowUpOfRunId")
        .and_then(Value::as_str)
        && let Some(ended) = super::mutations::runs(connection, thread_id)?
            .into_iter()
            .find(|run| str_field(run, "id") == Some(source))
    {
        return decide_queue_message(connection, command, &ended, None, None, settings);
    }
    // A scheduled fresh run is a side conversation, so it does not drop the fork's context.
    let fresh_supersedes = command.extra.get("freshContext") == Some(&json!(true))
        && command
            .extra
            .get("scheduledTaskId")
            .is_none_or(Value::is_null);
    if let Some(transfer) = super::fork_dispatch::pending_fork_transfer(connection, thread_id)? {
        if fresh_supersedes {
            return Err(Refusal(
                "A fresh session can't start while a fork or merge is still being applied.".into(),
            ));
        }
        return super::fork_dispatch::decide_fork_dispatch(
            connection, command, &thread, &transfer, settings,
        );
    }
    // A thread created without a first message has no provider thread until its first send.
    if thread["activeProviderThreadId"].is_null()
        && super::mutations::runs(connection, thread_id)?.is_empty()
    {
        return decide_first_dispatch(connection, command, &thread, settings);
    }
    let mut provider_thread_id = str_field(&thread, "activeProviderThreadId")
        .ok_or_else(|| Refusal("The thread has no provider thread to continue.".into()))?
        .to_owned();
    let mut provider_thread = require(
        connection,
        "orchestration_v2_projection_provider_threads",
        "provider_thread_id",
        &provider_thread_id,
        "Provider thread",
    )?;
    let model_selection = command
        .model_selection
        .as_ref()
        .map(serde_json::to_value)
        .transpose()
        .map_err(json_error)?
        .unwrap_or_else(|| super::or_null(&thread, "modelSelection"));
    let instance_id = str_field(&model_selection, "instanceId")
        .unwrap_or_default()
        .to_owned();
    super::goal_command::ensure_supported(
        settings,
        &instance_id,
        &command.text,
        command.attachments.len(),
    )?;
    let fresh = command.extra.get("freshContext") == Some(&json!(true));
    let merge_backs = super::fork_dispatch::pending_merge_backs(connection, thread_id)?;
    super::fork_dispatch::refuse_mixed_merge_backs(thread_id, &merge_backs)?;
    if fresh && !merge_backs.is_empty() {
        return Err(Refusal(
            "Send a message without /clear to apply the merged context first.".into(),
        ));
    }
    // Another provider continues from a handoff of what it has not seen; a fresh start needs none.
    if !fresh && str_field(&provider_thread, "providerInstanceId") != Some(instance_id.as_str()) {
        return super::switch::decide_switch_dispatch(
            connection,
            command,
            &thread,
            &model_selection,
            settings,
            merge_backs,
            &live_sessions.busy,
        );
    }
    let ordinal = next_run_ordinal(connection, thread_id)?;
    let now = crate::time::now_iso();
    let scope_id = ids::root_scope(thread_id);
    // Not a stored scope's folder: the thread may have moved since.
    let cwd = match str_field(&thread, "worktreePath") {
        Some(worktree) => worktree.to_owned(),
        None => project_root(
            connection,
            str_field(&thread, "projectId").unwrap_or_default(),
        )?,
    };
    let mut fresh_detaches = (Vec::new(), Vec::new());
    if fresh {
        // `/clear`: a new native conversation on a new provider thread and session.
        let driver = instance_driver(settings, &instance_id);
        provider_thread_id = ids::pending_provider_thread(&driver, &ids::run(thread_id, ordinal));
        let session_id = ids::provider_session(&instance_id, thread_id);
        fresh_detaches = fresh_context_detaches(
            connection,
            command,
            &thread,
            &model_selection,
            settings,
            &live_sessions.busy,
            &now,
        )?;
        provider_thread = json!({
            "id": provider_thread_id,
            "driver": driver,
            "providerInstanceId": instance_id,
            "providerSessionId": session_id,
            "appThreadId": thread_id,
            "ownerNodeId": null,
            "nativeThreadRef": null,
            "nativeConversationHeadRef": null,
            "status": "not_loaded",
            "firstRunOrdinal": ordinal,
            "lastRunOrdinal": ordinal,
            "handoffIds": [],
            "forkedFrom": null,
            "createdAt": now,
            "updatedAt": now,
        });
    } else {
        if provider_thread["providerSessionId"].is_null() {
            provider_thread["providerSessionId"] =
                json!(ids::provider_session(&instance_id, thread_id));
        }
        provider_thread["lastRunOrdinal"] = json!(ordinal);
        if provider_thread.get("pendingBackgroundTasks").is_none() {
            provider_thread["pendingBackgroundTasks"] = json!([]);
        }
        if provider_thread.get("goal").is_none() {
            provider_thread["goal"] = Value::Null;
        }
        provider_thread["updatedAt"] = json!(now);
    }
    // The run consumes a pending merge-back as a handoff of the fork's rows.
    let merge = if fresh {
        None
    } else {
        let capabilities = super::fork_dispatch::driver_capabilities(
            &instance_driver(settings, &instance_id),
            &instance_id,
        )
        .unwrap_or(Value::Null);
        super::fork_dispatch::prepare_merge_back(
            connection,
            thread_id,
            merge_backs,
            &ids::run(thread_id, ordinal),
            &provider_thread_id,
            &instance_id,
            &capabilities,
            &now,
        )?
    };
    if merge.is_some() {
        if provider_thread["status"] != "error" {
            provider_thread["status"] = json!("active");
        }
        if provider_thread["firstRunOrdinal"].is_null() {
            provider_thread["firstRunOrdinal"] = json!(ordinal);
        }
    }
    let legacy = if fresh || merge.is_some() || !provider_thread["nativeThreadRef"].is_null() {
        None
    } else {
        let records = super::handoff_turn::Records::load(connection, thread_id).map_err(sql)?;
        let imported = super::handoff_turn::legacy_import_items(
            connection,
            &thread,
            records.context_boundary(),
        )
        .map_err(sql)?;
        let has_completed = records
            .runs
            .iter()
            .any(|run| str_field(run, "status") == Some("completed"));
        (!has_completed && !imported.is_empty()).then(|| {
            super::handoff::prepare_legacy_import(
                thread_id,
                &ids::run(thread_id, ordinal),
                &provider_thread_id,
                &instance_id,
                &imported,
                &now,
            )
        })
    };
    if let Some(legacy) = &legacy {
        let mut handoff_ids = provider_thread["handoffIds"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        handoff_ids.push(legacy["id"].clone());
        provider_thread["handoffIds"] = json!(handoff_ids);
    }
    let driver = str_field(&provider_thread, "driver").map(str::to_owned);
    let creation_source = enum_text(&command.creation_source).unwrap_or_else(|| "web".into());
    let start = RunStart {
        thread_id,
        instance_id: &instance_id,
        model_selection: &model_selection,
        provider_thread_id: &provider_thread_id,
        ordinal,
        message_id: &command.message_id,
        text: &command.text,
        attachments: serde_json::to_value(&command.attachments).map_err(json_error)?,
        creation_source: &creation_source,
        created_by: message_actor(command),
        status: "starting",
        checkpoint_scope_id: Some(&scope_id),
        now: &now,
        context: command.extra.get("context").filter(|c| c.is_object()),
    };
    let RunIds { run, node } = start.ids();
    let (mut events, mut effects, visited) = dispatch_preamble(connection, &thread, command, &now)?;
    events.extend(released_queue(connection, command, &now)?);
    events.extend(super::switch::selection_event(
        &visited,
        &model_selection,
        &now,
    ));
    events.push(
        Event::new(
            thread_id,
            "provider-thread.updated",
            &now,
            canonical_provider_thread(provider_thread),
        )
        // The handoff path writes the thread without its driver.
        .driver(driver.as_deref().filter(|_| merge.is_none()))
        .instance(Some(&instance_id)),
    );
    if let Some(merge) = &merge {
        events.extend(merge.events(thread_id, &run, &instance_id, &now));
    }
    if let Some(legacy) = &legacy {
        events.push(
            Event::new(thread_id, "context-handoff.updated", &now, legacy.clone())
                .run(Some(&run))
                .instance(Some(&instance_id)),
        );
    }
    let mut run_events = start.events(None);
    if let Some(handoff) = merge
        .as_ref()
        .map(|merge| &merge.handoff)
        .or(legacy.as_ref())
        && let Some(created) = run_events.iter_mut().find(|e| e.kind == "run.created")
    {
        created.payload["contextHandoffId"] = handoff["id"].clone();
    }
    if let Some(created) = run_events.iter_mut().find(|e| e.kind == "run.created") {
        stamp_run(connection, command, &creation_source, &mut created.payload)?;
    }
    if fresh && let Some(created) = run_events.iter_mut().find(|e| e.kind == "run.created") {
        created.payload["freshContext"] = json!(true);
        created.payload = canonical_run(created.payload.take());
    }
    events.extend(run_events);
    let scope = json!({
        "id": scope_id,
        "threadId": thread_id,
        "runId": run,
        "nodeId": node,
        "parentScopeId": null,
        "providerThreadId": provider_thread_id,
        "kind": "root_run",
        "ordinalWithinParent": 0,
        "advancesAppRunCount": true,
        "cwd": cwd,
        "createdAt": now,
    });
    events.push(
        Event::new(thread_id, "checkpoint-scope.created", &now, scope)
            .run(Some(&run))
            .node(Some(&node))
            .instance(Some(&instance_id)),
    );
    if let Some(merge) = &merge {
        events.push(
            super::fork_dispatch::HandoffItem {
                thread_id,
                run: &run,
                node: &node,
                provider_thread_id: &provider_thread_id,
                ordinal: ordinal * 100 - 1,
                title: "Merge-back context",
                handoff: &merge.handoff,
                source_runs: &[&merge.source_run],
                instance: &instance_id,
                model: &model_selection["model"],
                now: &now,
            }
            .event(),
        );
    }
    let mut message_events = start.message_events();
    stamp_user_message(&mut message_events, &command.extra, fresh);
    // A handoff's own row already shows the change of model.
    if merge.is_none()
        && let Some(switch) = super::queued_start::model_switch_since(
            connection,
            thread_id,
            &super::mutations::runs(connection, thread_id)?,
            &model_selection,
        )?
        && let Some(item) = message_events
            .iter_mut()
            .find(|event| event.kind == "turn-item.updated")
    {
        item.payload["modelSwitch"] = switch;
        item.payload = canonical_user_item(item.payload.take());
    }
    // A scheduled message that names no model runs on the thread's pick when it starts.
    if command.model_selection.is_none()
        && command
            .extra
            .get("scheduledTaskId")
            .is_some_and(Value::is_string)
        && let Some(event) = message_events
            .iter_mut()
            .find(|e| e.kind == "message.updated")
    {
        event.payload["followsThreadSelection"] = json!(true);
        event.payload = super::delegation::canonical_message(event.payload.take());
    }
    stamp_notice(connection, command, &mut message_events)?;
    events.extend(message_events);
    events.extend(fresh_detaches.0);
    effects.extend(fresh_detaches.1);
    effects.push(Effect {
        id: format!("effect:{}:provider-turn.start:{run}", command.command_id),
        command_id: command.command_id.clone(),
        thread_id: thread_id.to_owned(),
        request: json!({"type": "provider-turn.start", "runId": run}),
    });
    Ok(Plan { events, effects })
}

/// `dispatchMessage` with `queue_after_active`: the message waits as a queued run behind the
/// active one; the run-end reaction starts it ([`super::queued_start::decide_start_next_queued`]).
#[allow(clippy::too_many_lines)]
/// `message.dispatch` that steers the running turn (`dispatchSteerIntoRun`).
fn decide_steer(
    connection: &Connection,
    command: &MessageDispatch,
    target: &str,
    force_restart: bool,
    live_sessions: &LiveSessions,
    settings: &Map<String, Value>,
) -> Result<Plan, Refusal> {
    let thread_id = command.thread_id.as_str();
    let thread = super::mutations::load_thread(connection, thread_id)?;
    refuse_inactive_thread(&thread, thread_id)?;
    let now = crate::time::now_iso();
    let (mut events, mut effects, _) = dispatch_preamble(connection, &thread, command, &now)?;
    let completion = delegated_completion(command).cloned();
    let text = match &completion {
        Some(completion) => super::delivery::wake_message_text(connection, thread_id, completion)?,
        None => command.text.clone(),
    };
    let notice = completion
        .map(|completion| ("delegatedCompletion", completion))
        .or_else(|| {
            let notification = command.extra.get("notification")?;
            (!notification.is_null()).then(|| ("notification", notification.clone()))
        });
    // A wake runs on what the turn it joins already runs on.
    let target_selection = match &notice {
        Some(_) => super::delivery::run_by_id(connection, target)?
            .map(|run| super::or_null(&run, "modelSelection"))
            .filter(|selection| !selection.is_null()),
        None => None,
    };
    let model_selection = match (target_selection, &command.model_selection) {
        (Some(selection), _) => selection,
        (None, Some(selection)) => serde_json::to_value(selection).map_err(json_error)?,
        (None, None) => super::or_null(&thread, "modelSelection"),
    };
    let input = super::steer::SteerInput {
        settings,
        command_id: command.command_id.as_str(),
        promoted: false,
        thread_id,
        message_id: command.message_id.as_str(),
        text: &text,
        attachments: serde_json::to_value(&command.attachments).map_err(json_error)?,
        context: command.extra.get("context").cloned(),
        created_by: json!(message_actor(command)),
        creation_source: json!(enum_text(&command.creation_source).unwrap_or_else(|| "web".into())),
        model_selection,
        sender: super::steer::sender_fields(&json!(command.extra)),
        notice,
    };
    let (steer_events, steer_effects) =
        super::steer::steer_into_run(connection, &input, target, force_restart, live_sessions)?;
    events.extend(steer_events);
    effects.extend(steer_effects);
    Ok(Plan { events, effects })
}

fn refuse_inactive_thread(thread: &Value, thread_id: &str) -> Result<(), Refusal> {
    if thread.get("deletedAt").is_some_and(|d| !d.is_null()) {
        return Err(Refusal(format!("Thread {thread_id} is deleted.")));
    }
    if thread.get("archivedAt").is_some_and(|a| !a.is_null()) {
        return Err(Refusal(format!("Thread {thread_id} is archived.")));
    }
    Ok(())
}

/// Client messages that start or queue a run resume held queues (`heldRunsToRelease`); server
/// continuations and scheduled tasks do not.
pub(super) fn released_queue(
    connection: &Connection,
    command: &MessageDispatch,
    now: &str,
) -> Result<Vec<Event>, Refusal> {
    let has = |key: &str| command.extra.get(key).is_some_and(|value| !value.is_null());
    if message_actor(command) != "user"
        || has("scheduledTaskId")
        || has("steerFollowUpOfRunId")
        || !matches!(
            enum_text(&command.creation_source).as_deref(),
            Some("web" | "mobile")
        )
    {
        return Ok(Vec::new());
    }
    let thread_id = command.thread_id.as_str();
    Ok(queued_runs(connection, thread_id)?
        .into_iter()
        .filter(|run| run["queueHeld"] == true)
        .map(|mut run| {
            run["queueHeld"] = json!(false);
            let id = str_field(&run, "id").map(str::to_owned);
            let instance = str_field(&run, "providerInstanceId").map(str::to_owned);
            Event::new(thread_id, "run.updated", now, run)
                .run(id.as_deref())
                .instance(instance.as_deref())
        })
        .collect())
}

/// What any send does to the thread first (`dispatchMessage`): the prefix, then the first-title
/// request. Each event starts from the thread the previous one left.
pub(super) fn dispatch_preamble(
    connection: &Connection,
    thread: &Value,
    command: &MessageDispatch,
    now: &str,
) -> Result<(Vec<Event>, Vec<Effect>, Value), Refusal> {
    let thread_id = command.thread_id.as_str();
    let maintenance = super::titles::is_maintenance(&command.text, command.attachments.len());
    let (mut events, mut current) = dispatch_prefix(thread, thread_id, now, maintenance);
    let send = super::titles::Send {
        command_id: command.command_id.as_str(),
        message_id: command.message_id.as_str(),
        text: &command.text,
        attachments: command.attachments.len(),
        created_by_user: enum_text(&command.created_by).as_deref() == Some("user"),
        title_seed: command.title_seed.as_deref(),
    };
    let mut effects = Vec::new();
    if let Some((event, effect)) =
        super::titles::initial_title(connection, &mut current, thread_id, &send, now)?
    {
        events.push(event);
        effects.push(effect);
    }
    Ok((events, effects, current))
}

/// What any send does to the thread first: a read watermark (not for `/compact` or `/logout`),
/// then it wakes and unsettles.
fn dispatch_prefix(
    thread: &Value,
    thread_id: &str,
    now: &str,
    maintenance: bool,
) -> (Vec<Event>, Value) {
    let now_ms = crate::time::parse_iso(now).unwrap_or_default();
    let mut events = Vec::new();
    let mut current = thread.clone();
    let thread = &mut current;
    let instance = str_field(thread, "providerInstanceId").map(str::to_owned);
    let thread_event = |kind: &'static str, payload: Value| {
        Event::new(
            thread_id,
            kind,
            now,
            super::mutations::canonical_thread(payload),
        )
        .instance(instance.as_deref())
    };
    if !maintenance && thread.get("lastVisitedAt").is_none_or(Value::is_null) {
        thread["lastVisitedAt"] = json!(crate::time::format_iso(now_ms - 1));
        events.push(thread_event("thread.metadata-updated", thread.clone()));
    }
    if thread.get("settledOverride").is_some_and(|o| !o.is_null()) {
        let was_active = str_field(thread, "settledOverride") == Some("active");
        thread["settledOverride"] = Value::Null;
        thread["settledAt"] = Value::Null;
        thread["unsettledAt"] = if was_active {
            super::or_null(thread, "unsettledAt")
        } else {
            json!(now)
        };
        thread["updatedAt"] = json!(now);
        events.push(thread_event("thread.unsettled", thread.clone()));
    }
    if thread.get("snoozedUntil").is_some_and(|s| !s.is_null()) {
        thread["snoozedUntil"] = Value::Null;
        thread["snoozedAt"] = Value::Null;
        thread["updatedAt"] = json!(now);
        events.push(thread_event("thread.unsnoozed", thread.clone()));
    }
    (events, current)
}

/// `queueTailModelSelection`: the selection the thread will be on once every queued run has
/// started.
fn queue_tail_model_selection(
    connection: &Connection,
    queued: &[Value],
    thread: &Value,
) -> Result<Value, Refusal> {
    for run in queued.iter().rev() {
        let message = super::steer::queued_message(
            connection,
            str_field(run, "userMessageId").unwrap_or_default(),
        )?;
        if !message.as_ref().is_some_and(follows_current_conversation) {
            return Ok(super::or_null(run, "modelSelection"));
        }
    }
    Ok(super::or_null(thread, "modelSelection"))
}

/// `followsCurrentConversation` for a stored message.
fn follows_current_conversation(message: &Value) -> bool {
    let present = |key: &str| message.get(key).is_some_and(|v| !v.is_null());
    let buffered = str_field(message, "createdBy") == Some("agent")
        && str_field(message, "creationSource") == Some("provider")
        && present("notification")
        && !present("delegatedCompletion");
    present("delegatedCompletion")
        || message.get("followsThreadSelection") == Some(&json!(true))
        || (message.pointer("/notification/source/kind") == Some(&json!("monitor")) && !buffered)
}

fn decide_queue_message(
    connection: &Connection,
    command: &MessageDispatch,
    active: &Value,
    steer_when_ready: Option<&str>,
    stop: Option<super::steer::QueuedStop>,
    settings: &Map<String, Value>,
) -> Result<Plan, Refusal> {
    let thread_id = command.thread_id.as_str();
    let thread = super::mutations::load_thread(connection, thread_id)?;
    refuse_inactive_thread(&thread, thread_id)?;
    if !super::fork_dispatch::pending_merge_backs(connection, thread_id)?.is_empty() {
        return Err(Refusal(format!(
            "Thread {thread_id} has a pending merge-back transfer; queued merge-back consumption is not implemented yet."
        )));
    }
    let fresh = command.extra.get("freshContext") == Some(&json!(true));
    let scheduled = command
        .extra
        .get("scheduledTaskId")
        .filter(|id| id.is_string());
    let mut provider_thread_id = str_field(&thread, "activeProviderThreadId")
        .ok_or_else(|| {
            Refusal(format!(
                "Active run {} has no provider thread for queued dispatch.",
                str_field(active, "id").unwrap_or_default()
            ))
        })?
        .to_owned();
    let now = crate::time::now_iso();
    let (mut events, preamble_effects, _) = dispatch_preamble(connection, &thread, command, &now)?;
    let queued = queued_runs(connection, thread_id)?;
    let released = released_queue(connection, command, &now)?;
    let was_released = !released.is_empty();
    events.extend(released);
    let notification = command.extra.get("notification").filter(|n| n.is_object());
    let buffered = message_actor(command) == "agent"
        && enum_text(&command.creation_source).as_deref() == Some("provider")
        && notification.is_some()
        && delegated_completion(command).is_none();
    let follows_current = delegated_completion(command).is_some()
        || (notification.is_some_and(|n| n.pointer("/source/kind") == Some(&json!("monitor")))
            && !buffered);
    // `followsThreadSelection`: a message that names no model runs on the thread's pick when it
    // starts, not a copy from now.
    let follows_thread = command.model_selection.is_none()
        && (scheduled.is_some() || (!follows_current && !buffered));
    let steer_follow_up_of_active = command
        .extra
        .get("steerFollowUpOfRunId")
        .and_then(Value::as_str)
        == str_field(active, "id");
    let model_selection = match &command.model_selection {
        Some(selection) => serde_json::to_value(selection).map_err(json_error)?,
        None if steer_when_ready.is_none()
            && stop.is_none()
            && !steer_follow_up_of_active
            && !follows_current
            && !buffered =>
        {
            queue_tail_model_selection(connection, &queued, &thread)?
        }
        None => super::or_null(&thread, "modelSelection"),
    };
    let instance_id = str_field(&model_selection, "instanceId")
        .unwrap_or_default()
        .to_owned();
    super::goal_command::ensure_supported(
        settings,
        &instance_id,
        &command.text,
        command.attachments.len(),
    )?;
    let ordinal = next_run_ordinal(connection, thread_id)?;
    let run_id = ids::run(thread_id, ordinal);
    let node_id = ids::root_node(&run_id);
    let attempt_id = ids::attempt(&run_id, 1);
    // A message for another instance runs on that instance's latest root provider thread.
    let queue_instance = read_payload(
        connection,
        "orchestration_v2_projection_provider_threads",
        "provider_thread_id",
        &provider_thread_id,
    )
    .map_err(sql)?
    .and_then(|thread| str_field(&thread, "providerInstanceId").map(str::to_owned));
    let mut switches = false;
    if !fresh && queue_instance.as_deref() != Some(instance_id.as_str()) {
        match super::switch::latest_root_provider_thread(connection, thread_id, &instance_id)? {
            Some(existing) => {
                provider_thread_id = str_field(&existing, "id").unwrap_or_default().to_owned();
            }
            None => switches = true,
        }
    }
    // A fresh start reserves its own provider thread; it gets a native conversation at start.
    let reserved = (fresh || switches).then(|| {
        let driver = instance_driver(settings, &instance_id);
        provider_thread_id = ids::pending_provider_thread(&driver, &run_id);
        json!({
            "id": provider_thread_id,
            "driver": driver,
            "providerInstanceId": instance_id,
            "providerSessionId": null,
            "appThreadId": thread_id,
            "ownerNodeId": null,
            "nativeThreadRef": null,
            "nativeConversationHeadRef": null,
            "status": "not_loaded",
            "firstRunOrdinal": null,
            "lastRunOrdinal": null,
            "handoffIds": [],
            "forkedFrom": null,
            "createdAt": now,
            "updatedAt": now,
        })
    });
    let scope_id = ids::root_scope(thread_id);
    // Not the stored scope's folder: the thread may have moved since its last run.
    let cwd = match str_field(&thread, "worktreePath") {
        Some(worktree) => worktree.to_owned(),
        None => project_root(
            connection,
            str_field(&thread, "projectId").unwrap_or_default(),
        )?,
    };
    let queue_held = !was_released
        && !stop.as_ref().is_some_and(|stop| stop.skips_held)
        && queued
            .iter()
            .any(|run| run.get("queueHeld") == Some(&json!(true)));
    // A restart cancels its run; nobody knows whether the provider read the steer, so a person
    // decides.
    let queue_held = queue_held
        || (steer_follow_up_of_active && str_field(active, "status") == Some("cancelled"));
    let position = |run: &Value| {
        run["queuePosition"]
            .as_i64()
            .unwrap_or_else(|| run["ordinal"].as_i64().unwrap_or_default())
    };
    let follow_up_after = command
        .extra
        .get("steerFollowUpAfterRunOrdinal")
        .and_then(Value::as_i64);
    let earlier_steers = match follow_up_after {
        Some(_) => earlier_message_ids(connection, thread_id, &command.message_id).map_err(sql)?,
        None => Vec::new(),
    };
    let queue_position = queued
        .iter()
        .filter(|run| {
            follow_up_after.is_none_or(|after| {
                run["ordinal"].as_i64().unwrap_or_default() <= after
                    || str_field(run, "userMessageId")
                        .is_some_and(|id| earlier_steers.iter().any(|earlier| earlier == id))
            })
        })
        .map(position)
        .fold(0, i64::max)
        + 1;
    let queue_position = if stop.is_some() { 1 } else { queue_position };
    let mut run = json!({
        "id": run_id,
        "threadId": thread_id,
        "ordinal": ordinal,
        "providerInstanceId": instance_id,
        "modelSelection": model_selection,
        "providerThreadId": provider_thread_id,
        "userMessageId": command.message_id,
        "rootNodeId": node_id,
        "activeAttemptId": attempt_id,
        "status": "queued",
    });
    if command.extra.get("explicitQueue") == Some(&json!(true)) {
        run["explicitQueue"] = json!(true);
    }
    if fresh {
        run["freshContext"] = json!(true);
    }
    if let Some(target) = steer_when_ready {
        run["steerWhenReadyRunId"] = json!(target);
    }
    if queue_held {
        run["queueHeld"] = json!(true);
    }
    if let Some(schema) = output_schema(command)? {
        run["outputSchema"] = schema;
    }
    for (key, value) in [
        ("queuePosition", json!(queue_position)),
        ("requestedAt", json!(now)),
        ("startedAt", Value::Null),
        ("completedAt", Value::Null),
        ("checkpointId", Value::Null),
        ("contextHandoffId", Value::Null),
    ] {
        run[key] = value;
    }
    let run = canonical_run(run);
    let creation_source = enum_text(&command.creation_source).unwrap_or_else(|| "web".into());
    let mut message =
        json!({"createdBy": message_actor(command), "creationSource": creation_source});
    if let Some(id) = scheduled {
        message["scheduledTaskId"] = id.clone();
    }
    if let Some(sender) = command
        .extra
        .get("senderThreadId")
        .filter(|s| s.is_string())
    {
        message["senderThreadId"] = sender.clone();
    }
    if let Some(sender) = command.extra.get("linkedSender").filter(|s| s.is_object()) {
        message["linkedSender"] = sender.clone();
    }
    if let Some(kind) = command
        .extra
        .get("idleCompaction")
        .filter(|kind| kind.is_string())
    {
        message["idleCompaction"] = kind.clone();
    }
    if follows_thread {
        message["followsThreadSelection"] = json!(true);
    }
    for (key, value) in [
        ("id", json!(command.message_id)),
        ("threadId", json!(thread_id)),
        ("runId", json!(run_id)),
        ("nodeId", json!(node_id)),
        ("role", json!("user")),
        ("text", json!(command.text)),
    ] {
        message[key] = value;
    }
    if let Some(context) = command.extra.get("context") {
        message["context"] = context.clone();
    }
    message["attachments"] = serde_json::to_value(&command.attachments).map_err(json_error)?;
    message["streaming"] = json!(false);
    message["createdAt"] = json!(now);
    message["updatedAt"] = json!(now);
    if let Some(notification) = command.extra.get("notification").filter(|n| n.is_object()) {
        message["notification"] = notification.clone();
    }
    if let Some(completion) = delegated_completion(command) {
        message["text"] = json!(super::delivery::wake_message_text(
            connection, thread_id, completion
        )?);
        message["delegatedCompletion"] = completion.clone();
        if let Value::Object(fields) = &mut message {
            fields.remove("followsThreadSelection");
        }
    }
    let message = super::delegation::canonical_message(message);
    let tag = |event: Event| {
        event
            .run(Some(&run_id))
            .node(Some(&node_id))
            .instance(Some(&instance_id))
    };
    if let Some(reserved) = reserved {
        events.push(
            Event::new(
                thread_id,
                "provider-thread.updated",
                &now,
                canonical_provider_thread(reserved),
            )
            .instance(Some(&instance_id)),
        );
    }
    events.push(tag(Event::new(thread_id, "run.created", &now, run)));
    if follow_up_after.is_some() {
        for behind in queued.iter().filter(|run| position(run) >= queue_position) {
            let mut moved = behind.clone();
            if was_released && moved.get("queueHeld") == Some(&json!(true)) {
                moved["queueHeld"] = json!(false);
            }
            moved["queuePosition"] = json!(position(behind) + 1);
            events.push(
                Event::new(thread_id, "run.updated", &now, moved)
                    .run(str_field(behind, "id"))
                    .instance(str_field(behind, "providerInstanceId")),
            );
        }
    }
    events.extend([
        tag(Event::new(
            thread_id,
            "run-attempt.created",
            &now,
            json!({
                "id": attempt_id,
                "runId": run_id,
                "attemptOrdinal": 1,
                "rootNodeId": node_id,
                "providerInstanceId": instance_id,
                "providerThreadId": provider_thread_id,
                "providerTurnId": null,
                "reason": "initial",
                "status": "pending",
                "startedAt": null,
                "completedAt": null,
            }),
        )),
        tag(Event::new(
            thread_id,
            "node.updated",
            &now,
            json!({
                "id": node_id,
                "threadId": thread_id,
                "runId": run_id,
                "parentNodeId": null,
                "rootNodeId": node_id,
                "kind": "root_turn",
                "status": "pending",
                "countsForRun": true,
                "providerThreadId": provider_thread_id,
                "providerTurnId": null,
                "nativeItemRef": null,
                "runtimeRequestId": null,
                "checkpointScopeId": scope_id,
                "startedAt": null,
                "completedAt": null,
            }),
        )),
        tag(Event::new(
            thread_id,
            "checkpoint-scope.created",
            &now,
            json!({
                "id": scope_id,
                "threadId": thread_id,
                "runId": run_id,
                "nodeId": node_id,
                "parentScopeId": null,
                "providerThreadId": provider_thread_id,
                "kind": "root_run",
                "ordinalWithinParent": 0,
                "advancesAppRunCount": true,
                "cwd": cwd,
                "createdAt": now,
            }),
        )),
        tag(Event::new(thread_id, "message.updated", &now, message)),
    ]);
    // A message that already has a timeline item (a steer turned follow-up) waits in the queue.
    if let Some(mut item) = read_payload(
        connection,
        "orchestration_v2_projection_turn_items",
        "turn_item_id",
        &ids::user_turn_item(&command.message_id),
    )
    .map_err(sql)?
    .filter(|item| str_field(item, "type") == Some("user_message"))
    {
        item["runId"] = json!(run_id);
        item["nodeId"] = json!(node_id);
        item["providerThreadId"] = json!(provider_thread_id);
        item["providerTurnId"] = Value::Null;
        item["inputIntent"] = json!("queued_turn");
        item["status"] = json!("pending");
        item["startedAt"] = Value::Null;
        item["completedAt"] = Value::Null;
        item["updatedAt"] = json!(now);
        events.push(tag(Event::new(thread_id, "turn-item.updated", &now, item)));
    }
    let mut effects = preamble_effects;
    if let Some(stop) = &stop {
        super::steer::stop_for_queued_command(
            connection,
            &command.command_id,
            thread_id,
            &run_id,
            Some(&stop.run_id),
            stop.reason,
            &now,
            &mut events,
            &mut effects,
        )?;
    }
    Ok(Plan { events, effects })
}

/// Messages before this one on the timeline: declined steers have newer runs but keep their place.
fn earlier_message_ids(
    connection: &Connection,
    thread_id: &str,
    message_id: &str,
) -> rusqlite::Result<Vec<String>> {
    connection
        .prepare(
            "SELECT json_extract(payload_json, '$.messageId')
             FROM orchestration_v2_projection_turn_items
             WHERE thread_id = ?1 AND type = 'user_message' AND ordinal < (
               SELECT ordinal FROM orchestration_v2_projection_turn_items
               WHERE turn_item_id = ?2)",
        )?
        .query_map([thread_id, &ids::user_turn_item(message_id)], |row| {
            row.get(0)
        })?
        .collect()
}

pub type SystemWrite = (Vec<Event>, Vec<Effect>);

/// `runtime-request.respond` for a live approval or question.
pub fn decide_respond(
    connection: &Connection,
    command: &RuntimeRequestRespond,
) -> Result<Plan, Refusal> {
    let thread_id = command.thread_id.as_str();
    let request = require(
        connection,
        "orchestration_v2_projection_runtime_requests",
        "runtime_request_id",
        &command.request_id,
        "Runtime request",
    )
    .map_err(|_| {
        Refusal(format!(
            "Runtime request {} was not found.",
            command.request_id
        ))
    })?;
    let status = str_field(&request, "status").unwrap_or_default();
    if status != "pending" {
        return Err(Refusal(format!(
            "Runtime request {} is {status}.",
            command.request_id
        )));
    }
    let capability = &request["responseCapability"];
    if str_field(capability, "type") != Some("live") {
        return Err(Refusal(
            "This server answers only live runtime requests.".into(),
        ));
    }
    let provider_session_id = str_field(capability, "providerSessionId")
        .unwrap_or_default()
        .to_owned();
    let session = read_payload(
        connection,
        "orchestration_v2_projection_provider_sessions",
        "provider_session_id",
        &provider_session_id,
    )
    .map_err(sql)?
    .ok_or_else(|| {
        Refusal(format!(
            "Provider session {provider_session_id} was not found."
        ))
    })?;
    let node_id = str_field(&request, "nodeId").unwrap_or_default().to_owned();
    let node = read_payload(
        connection,
        "orchestration_v2_projection_nodes",
        "node_id",
        &node_id,
    )
    .map_err(sql)?;
    let item = request_turn_item(connection, thread_id, &command.request_id)?;
    let decision = command
        .decision
        .as_ref()
        .and_then(|decision| enum_text(&Some(decision)));
    let answers = command.answers.clone().map(|answers| {
        answers
            .into_iter()
            .map(|(id, answer)| {
                let answer = match answer {
                    Value::Object(object) if object.contains_key("answers") => {
                        object.get("answers").cloned().unwrap_or(Value::Null)
                    }
                    other => other,
                };
                (id, answer)
            })
            .collect::<Map<String, Value>>()
    });
    if let (Some(item), Some(answers)) = (&item, &answers)
        && str_field(item, "type") == Some("user_input_request")
    {
        let ids: Vec<&str> = item["questions"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|q| str_field(q, "id"))
            .collect();
        if let Some(unknown) = answers.keys().find(|key| !ids.contains(&key.as_str())) {
            return Err(Refusal(format!(
                "No question has the id \"{unknown}\". Key each answer by a question id."
            )));
        }
    }
    let cancelled = matches!(decision.as_deref(), Some("decline" | "cancel"));
    let resolved_status = if cancelled { "cancelled" } else { "completed" };
    let mut replies = Vec::new();
    if let Some(item) = item
        .as_ref()
        .filter(|item| str_field(item, "type") == Some("user_input_request"))
        && !cancelled
    {
        for question in item["questions"].as_array().into_iter().flatten() {
            let answer = answers
                .as_ref()
                .and_then(|answers| answers.get(str_field(question, "id").unwrap_or_default()));
            let text = match answer {
                Some(Value::String(text)) if !text.trim().is_empty() => text.clone(),
                Some(Value::Array(items)) if !items.is_empty() => items
                    .iter()
                    .filter_map(Value::as_str)
                    .collect::<Vec<_>>()
                    .join(", "),
                _ => continue,
            };
            replies.push(format!(
                "{}\n{}",
                str_field(question, "question").unwrap_or_default(),
                text.trim()
            ));
        }
    }
    let now = crate::time::now_iso();
    let run_id = node
        .as_ref()
        .and_then(|node| str_field(node, "runId"))
        .map(str::to_owned);
    let driver = str_field(&session, "driver").map(str::to_owned);
    let instance = str_field(&session, "providerInstanceId").map(str::to_owned);
    let mut events = Vec::new();
    if !replies.is_empty() {
        let message_id = format!("async-answer:{}", command.request_id);
        let text = replies.join("\n\n");
        let provider_thread_id = item
            .as_ref()
            .and_then(|item| str_field(item, "providerThreadId"))
            .or_else(|| node.as_ref().and_then(|n| str_field(n, "providerThreadId")))
            .map(str::to_owned);
        let ordinal = next_turn_item_ordinal(connection, thread_id)?;
        let creation_source = command
            .extra
            .get("creationSource")
            .and_then(Value::as_str)
            .unwrap_or("web")
            .to_owned();
        let created_by = match command.extra.get("createdBy").and_then(Value::as_str) {
            Some("agent") => "agent",
            _ => "user",
        };
        events.push(
            Event::new(
                thread_id,
                "message.updated",
                &now,
                json!({
                    "createdBy": created_by,
                    "creationSource": creation_source,
                    "id": message_id,
                    "threadId": thread_id,
                    "runId": run_id,
                    "nodeId": node_id,
                    "role": "user",
                    "text": text,
                    "attachments": [],
                    "streaming": false,
                    "createdAt": now,
                    "updatedAt": now,
                }),
            )
            .run(run_id.as_deref())
            .node(Some(&node_id)),
        );
        events.push(
            Event::new(
                thread_id,
                "turn-item.updated",
                &now,
                json!({
                    "id": ids::user_turn_item(&message_id),
                    "threadId": thread_id,
                    "runId": run_id,
                    "nodeId": node_id,
                    "providerThreadId": provider_thread_id,
                    "providerTurnId": super::or_null(&request, "providerTurnId"),
                    "nativeItemRef": null,
                    "parentItemId": null,
                    "ordinal": ordinal,
                    "status": "completed",
                    "title": null,
                    "startedAt": now,
                    "completedAt": now,
                    "updatedAt": now,
                    "createdBy": created_by,
                    "creationSource": creation_source,
                    "type": "user_message",
                    "messageId": message_id,
                    "inputIntent": "steer",
                    "text": text,
                    "attachments": [],
                }),
            )
            .run(run_id.as_deref())
            .node(Some(&node_id)),
        );
    }
    let mut resolved = request.clone();
    resolved["status"] = json!("resolved");
    resolved["resolvedAt"] = json!(now);
    if let Some(decision) = &decision {
        resolved["decision"] = json!(decision);
    }
    if let Some(feedback) = &command.feedback {
        resolved["feedback"] = json!(feedback);
    }
    if let Some(answers) = &answers {
        resolved["answers"] = Value::Object(answers.clone());
    }
    let tag = |event: Event| {
        event
            .run(run_id.as_deref())
            .driver(driver.as_deref())
            .instance(instance.as_deref())
    };
    events.push(tag(Event::new(
        thread_id,
        "runtime-request.updated",
        &now,
        resolved,
    )
    .node(Some(&node_id))));
    if let Some(mut node) = node {
        node["status"] = json!(resolved_status);
        node["completedAt"] = json!(now);
        events.push(tag(
            Event::new(thread_id, "node.updated", &now, node).node(Some(&node_id))
        ));
    }
    if let Some(mut item) = item {
        let item_node = str_field(&item, "nodeId").map(str::to_owned);
        if str_field(&item, "type") == Some("user_input_request")
            && let Some(answers) = &answers
        {
            let question_text: Map<String, Value> = item["questions"]
                .as_array()
                .into_iter()
                .flatten()
                .map(|q| {
                    (
                        str_field(q, "id").unwrap_or_default().to_owned(),
                        super::or_null(q, "question"),
                    )
                })
                .collect();
            let answer = json!({
                "requestId": command.request_id,
                "answers": answers,
                "attachmentsByQuestionId": command.extra.get("attachmentsByQuestionId").cloned().unwrap_or_else(|| json!({})),
                "questionTextById": question_text,
            });
            item["questionAnswer"] = answer;
        }
        item["status"] = json!(resolved_status);
        item["completedAt"] = json!(now);
        item["updatedAt"] = json!(now);
        events.push(tag(
            Event::new(thread_id, "turn-item.updated", &now, item).node(item_node.as_deref())
        ));
    }
    // An answered question wakes a snoozed thread.
    if str_field(&request, "kind") == Some("user_input") && resolved_status == "completed" {
        let thread = super::mutations::load_thread(connection, thread_id)?;
        if thread.get("snoozedUntil").is_some_and(|s| !s.is_null()) {
            let mut awake = thread;
            awake["snoozedUntil"] = Value::Null;
            awake["snoozedAt"] = Value::Null;
            awake["updatedAt"] = json!(now);
            let instance = str_field(&awake, "providerInstanceId").map(str::to_owned);
            events.push(
                Event::new(thread_id, "thread.unsnoozed", &now, awake)
                    .instance(instance.as_deref()),
            );
        }
    }
    let mut request_effect = json!({
        "type": "runtime-request.respond",
        "providerSessionId": provider_session_id,
        "requestId": command.request_id,
    });
    if let Some(decision) = &decision {
        request_effect["decision"] = json!(decision);
    }
    if let Some(feedback) = &command.feedback {
        request_effect["feedback"] = json!(feedback);
    }
    if let Some(answers) = &answers {
        request_effect["answers"] = Value::Object(answers.clone());
    }
    Ok(Plan {
        events,
        effects: vec![Effect {
            id: format!(
                "effect:{}:runtime-request.respond:{}",
                command.command_id, command.request_id
            ),
            command_id: command.command_id.clone(),
            thread_id: thread_id.to_owned(),
            request: request_effect,
        }],
    })
}

/// `runtime-request.delivery.fail`: the answer stays recorded and the timeline says it may not have
/// arrived, instead of a run spinning with no question.
pub fn decide_delivery_fail(
    connection: &Connection,
    thread_id: &str,
    request_id: &str,
) -> Result<Plan, Refusal> {
    let thread = super::mutations::load_thread(connection, thread_id)?;
    let request = read_payload(
        connection,
        "orchestration_v2_projection_runtime_requests",
        "runtime_request_id",
        request_id,
    )
    .map_err(sql)?;
    let node = request
        .as_ref()
        .and_then(|request| str_field(request, "nodeId"))
        .map(|id| {
            read_payload(
                connection,
                "orchestration_v2_projection_nodes",
                "node_id",
                id,
            )
        })
        .transpose()
        .map_err(sql)?
        .flatten();
    let Some(node) = node.filter(|_| thread["deletedAt"].is_null()) else {
        return Ok(Plan::default());
    };
    let now = crate::time::now_iso();
    let item = json!({
        "id": format!("turn-item:runtime-request-delivery-failure:{request_id}"),
        "threadId": thread_id,
        "runId": node["runId"],
        "nodeId": node["id"],
        "providerThreadId": node["providerThreadId"],
        "providerTurnId": node["providerTurnId"],
        "nativeItemRef": null,
        "parentItemId": null,
        "ordinal": next_turn_item_ordinal(connection, thread_id)?,
        "status": "failed",
        "title": "Answer delivery not confirmed",
        "startedAt": now,
        "completedAt": now,
        "updatedAt": now,
        "type": "error",
        "failure": {
            "class": "transport_error",
            "message": "T3 Code could not confirm that your answer reached the agent. If the run stays stuck, stop it and try again.",
            "code": null,
            "retryable": null,
        },
    });
    Ok(Plan {
        events: vec![
            Event::new(thread_id, "turn-item.updated", &now, item)
                .run(str_field(&node, "runId"))
                .node(str_field(&node, "id"))
                .instance(str_field(&thread, "providerInstanceId")),
        ],
        effects: Vec::new(),
    })
}

fn request_turn_item(
    connection: &Connection,
    thread_id: &str,
    request_id: &str,
) -> Result<Option<Value>, Refusal> {
    let text: Option<String> = connection
        .query_row(
            "SELECT payload_json FROM orchestration_v2_projection_turn_items
             WHERE thread_id = ?1 AND type IN ('approval_request', 'user_input_request')
               AND json_extract(payload_json, '$.requestId') = ?2
             LIMIT 1",
            rusqlite::params![thread_id, request_id],
            |row| row.get(0),
        )
        .optional()
        .map_err(sql)?;
    text.map(|text| super::parse_payload(&text).map_err(sql))
        .transpose()
}

/// `ProjectionStore.getNextTurnItemOrdinal`; the commit still normalizes it into the run range.
pub(super) fn next_turn_item_ordinal(
    connection: &Connection,
    thread_id: &str,
) -> Result<i64, Refusal> {
    connection
        .query_row(
            "SELECT COALESCE(MAX(ordinal), 0) + 1 FROM orchestration_v2_turn_item_positions
             WHERE thread_id = ?1",
            [thread_id],
            |row| row.get(0),
        )
        .map_err(sql)
}

/// Tool calls and subagents of the thread still open after their turn (`pendingBackgroundTurnItems`).
fn open_background_items(
    connection: &Connection,
    thread_id: &str,
    runs: &[Value],
) -> Result<Vec<Value>, Refusal> {
    let rolled_back: HashSet<&str> = runs
        .iter()
        .filter(|run| str_field(run, "status") == Some("rolled_back"))
        .filter_map(|run| str_field(run, "id"))
        .collect();
    let items = super::delegation::payloads(
        connection,
        "SELECT payload_json FROM orchestration_v2_projection_turn_items
         WHERE thread_id = ?1
           AND json_extract(payload_json, '$.type') IN
             ('command_execution', 'dynamic_tool', 'subagent')
           AND json_extract(payload_json, '$.status') IN ('pending', 'running', 'waiting')
         ORDER BY ordinal",
        thread_id,
    )?;
    Ok(super::shell::pending_background_items(&items)
        .filter(|item| str_field(item, "runId").is_none_or(|run| !rolled_back.contains(run)))
        .cloned()
        .collect())
}

/// The thread's latest started run ended but work it started still runs, so Stop reaches it.
fn has_background_work(
    connection: &Connection,
    thread_id: &str,
    run: &Value,
    runs: &[Value],
    items: &[Value],
) -> Result<bool, Refusal> {
    let latest = runs
        .iter()
        .rev()
        .find(|run| str_field(run, "status") != Some("queued"));
    if latest.and_then(|latest| str_field(latest, "id")) != str_field(run, "id") {
        return Ok(false);
    }
    let thread = super::mutations::load_thread(connection, thread_id)?;
    let provider_threads = super::delegation::payloads(
        connection,
        "SELECT payload_json FROM orchestration_v2_projection_provider_threads
         WHERE thread_id = ?1",
        thread_id,
    )?;
    let active = runs.iter().any(|run| {
        matches!(
            str_field(run, "status"),
            Some("preparing" | "starting" | "running")
        )
    });
    Ok(!super::shell::derive_pending_background_work(
        str_field(run, "status"),
        &provider_threads,
        items,
        str_field(&thread, "activeProviderThreadId"),
        active,
        None,
    )
    .is_empty())
}

/// Stops for the thread's other live provider threads that hold background work, each at the
/// latest turn that owns some.
fn other_provider_interrupts(
    connection: &Connection,
    command_id: &str,
    thread_id: &str,
    provider_thread_id: &str,
    runs: &[Value],
    items: &[Value],
    live: &HashSet<String>,
) -> Result<Vec<Effect>, Refusal> {
    let mut latest: Vec<(String, String, i64)> = Vec::new();
    for item in items {
        let Some(turn) = str_field(item, "providerTurnId")
            .map(|id| {
                read_payload(
                    connection,
                    "orchestration_v2_projection_provider_turns",
                    "provider_turn_id",
                    id,
                )
            })
            .transpose()
            .map_err(sql)?
            .flatten()
        else {
            continue;
        };
        let (Some(owner), Some(turn_id)) =
            (str_field(&turn, "providerThreadId"), str_field(&turn, "id"))
        else {
            continue;
        };
        if owner == provider_thread_id {
            continue;
        }
        let ordinal = runs
            .iter()
            .find(|run| str_field(run, "id") == str_field(item, "runId"))
            .and_then(|run| run["ordinal"].as_i64())
            .unwrap_or(-1);
        match latest.iter_mut().find(|(known, ..)| known == owner) {
            Some(entry) if ordinal > entry.2 => {
                entry.1 = turn_id.to_owned();
                entry.2 = ordinal;
            }
            Some(_) => {}
            None => latest.push((owner.to_owned(), turn_id.to_owned(), ordinal)),
        }
    }
    let mut effects = Vec::new();
    for (owner, turn_id, _) in latest {
        let provider_thread = read_payload(
            connection,
            "orchestration_v2_projection_provider_threads",
            "provider_thread_id",
            &owner,
        )
        .map_err(sql)?;
        if let Some(session) = provider_thread
            .as_ref()
            .and_then(|thread| str_field(thread, "providerSessionId"))
            .filter(|session| live.contains(*session))
        {
            effects.push(interrupt_effect(
                command_id, thread_id, session, &owner, &turn_id,
            ));
        }
    }
    Ok(effects)
}

fn interrupt_effect(
    command_id: &str,
    thread_id: &str,
    provider_session_id: &str,
    provider_thread_id: &str,
    provider_turn_id: &str,
) -> Effect {
    Effect {
        id: format!("effect:{command_id}:provider-turn.interrupt:{provider_turn_id}"),
        command_id: command_id.to_owned(),
        thread_id: thread_id.to_owned(),
        request: json!({
            "type": "provider-turn.interrupt",
            "providerSessionId": provider_session_id,
            "providerThreadId": provider_thread_id,
            "providerTurnId": provider_turn_id,
        }),
    }
}

/// `run.interrupt` (and `thread.stop` on the thread's active run). `live` holds the live provider
/// session ids; without it every session counts as live. `hold_queue`: Stop, which also holds the
/// queue and drops every result still owed to the thread.
pub fn decide_interrupt(
    connection: &Connection,
    command_id: &str,
    thread_id: &str,
    run_id: Option<&str>,
    reason: Option<&str>,
    live: Option<&HashSet<String>>,
    hold_queue: bool,
) -> Result<Plan, Refusal> {
    let run = match run_id {
        Some(run_id) => require(
            connection,
            "orchestration_v2_projection_runs",
            "run_id",
            run_id,
            "Run",
        )?,
        None => active_run(connection, thread_id)?
            .ok_or_else(|| Refusal("The thread has no active run to stop.".into()))?,
    };
    let run_id = str_field(&run, "id").unwrap_or_default().to_owned();
    let status = str_field(&run, "status").unwrap_or_default().to_owned();
    let not_interruptible = || Refusal(format!("Run {run_id} is not interruptible."));
    let node_id = str_field(&run, "rootNodeId").unwrap_or_default().to_owned();
    let root = read_payload(
        connection,
        "orchestration_v2_projection_nodes",
        "node_id",
        &node_id,
    )
    .map_err(sql)?
    .ok_or_else(not_interruptible)?;
    let provider_thread_id = str_field(&run, "providerThreadId")
        .ok_or_else(not_interruptible)?
        .to_owned();
    let provider_thread = read_payload(
        connection,
        "orchestration_v2_projection_provider_threads",
        "provider_thread_id",
        &provider_thread_id,
    )
    .map_err(sql)?
    .ok_or_else(not_interruptible)?;
    let attempt_id = str_field(&run, "activeAttemptId")
        .unwrap_or_default()
        .to_owned();
    let runs = super::mutations::runs(connection, thread_id)?;
    let items = open_background_items(connection, thread_id, &runs)?;
    let background = has_background_work(connection, thread_id, &run, &runs, &items)?;
    let provider_turn: Option<Value> = connection
        .query_row(
            "SELECT payload_json FROM orchestration_v2_projection_provider_turns
             WHERE thread_id = ?1 AND run_attempt_id = ?2 ORDER BY ordinal DESC LIMIT 1",
            rusqlite::params![thread_id, attempt_id],
            |row| row.get::<_, String>(0),
        )
        .optional()
        .map_err(sql)?
        .map(|text| super::parse_payload(&text))
        .transpose()
        .map_err(sql)?
        .filter(|turn| {
            background || status == "running" || str_field(turn, "status") == Some("running")
        });
    // A failed start has no provider turn. Its background work still belongs to the provider
    // thread, so Stop reaches that thread's latest turn.
    let provider_turn = match provider_turn {
        None if background => connection
            .query_row(
                "SELECT payload_json FROM orchestration_v2_projection_provider_turns
                 WHERE provider_thread_id = ?1 ORDER BY ordinal DESC LIMIT 1",
                [&provider_thread_id],
                |row| row.get::<_, String>(0),
            )
            .optional()
            .map_err(sql)?
            .map(|text| super::parse_payload(&text))
            .transpose()
            .map_err(sql)?,
        found => found,
    };
    let instance = str_field(&run, "providerInstanceId").map(str::to_owned);
    let now = crate::time::now_iso();
    let message = reason.unwrap_or(RUN_STOPPED_BY_USER);
    let request_item_id = ids::run_signal_item(&run_id, "interrupt-request");
    let ordinal = next_turn_item_ordinal(connection, thread_id)?;
    let request_item = json!({
        "id": request_item_id,
        "threadId": thread_id,
        "runId": run_id,
        "nodeId": node_id,
        "providerThreadId": provider_thread_id,
        "providerTurnId": provider_turn.as_ref().map_or(Value::Null, |t| super::or_null(t, "id")),
        "nativeItemRef": null,
        "parentItemId": null,
        "ordinal": ordinal,
        "status": "completed",
        "title": "Interrupt requested",
        "startedAt": now,
        "completedAt": now,
        "updatedAt": now,
        "type": "run_interrupt_request",
        "message": message,
    });
    let tag = |event: Event| {
        event
            .run(Some(&run_id))
            .node(Some(&node_id))
            .instance(instance.as_deref())
    };
    let stop_remaining = |events: &mut Vec<Event>| -> Result<(), Refusal> {
        if !hold_queue {
            return super::cohort::dispose_interrupted(connection, thread_id, &run, &now, events);
        }
        let message = super::delivery::message_by_id(
            connection,
            str_field(&run, "userMessageId").unwrap_or_default(),
        )?;
        let owner = super::cohort::wake_owner(message.as_ref()).map_or(run_id.clone(), |o| o.0);
        super::mutations::hold_stopped_thread(
            connection,
            thread_id,
            command_id,
            Some(&owner),
            &now,
            events,
        )
    };
    let stop_tasks = Effect {
        id: format!("effect:{command_id}:delegated-tasks.stop"),
        command_id: command_id.to_owned(),
        thread_id: thread_id.to_owned(),
        request: match reason {
            Some(reason) => json!({"type": "delegated-tasks.stop", "reason": reason}),
            None => json!({"type": "delegated-tasks.stop"}),
        },
    };
    let Some(provider_turn) = provider_turn else {
        if !matches!(status.as_str(), "preparing" | "starting" | "running") {
            return Err(not_interruptible());
        }
        // Stopped before the provider turn started: settle the run here.
        super::mutations::cancel_unsettled(
            connection,
            &[thread_id.to_owned()],
            &["provider-turn.start", "provider-turn.restart"],
            &format!("Run {run_id} was interrupted before its provider turn started."),
            &now,
        )?;
        let attempt = require(
            connection,
            "orchestration_v2_projection_run_attempts",
            "attempt_id",
            &attempt_id,
            "Run attempt",
        )?;
        let mut events = vec![
            tag(Event::new(
                thread_id,
                "turn-item.updated",
                &now,
                request_item,
            )),
            tag(Event::new(
                thread_id,
                "turn-item.updated",
                &now,
                json!({
                    "id": ids::run_signal_item(&run_id, "interrupt-result"),
                    "threadId": thread_id,
                    "runId": run_id,
                    "nodeId": node_id,
                    "providerThreadId": provider_thread_id,
                    "providerTurnId": null,
                    "nativeItemRef": null,
                    "parentItemId": request_item_id,
                    "ordinal": ordinal + 1,
                    "status": "interrupted",
                    "title": "Interrupted",
                    "startedAt": now,
                    "completedAt": now,
                    "updatedAt": now,
                    "type": "run_interrupt_result",
                    "message": "Run interrupted before provider start",
                }),
            )),
        ];
        let preparation: Option<String> = connection
            .query_row(
                "SELECT payload_json FROM orchestration_v2_projection_turn_items
                 WHERE run_id = ?1 AND json_extract(payload_json, '$.type') = 'command_execution'
                   AND json_extract(payload_json, '$.input') = ?2
                   AND json_extract(payload_json, '$.status') = 'running'
                 ORDER BY ordinal LIMIT 1",
                [run_id.as_str(), WORKSPACE_PREPARATION_INPUT],
                |row| row.get(0),
            )
            .optional()
            .map_err(sql)?;
        if let Some(text) = preparation {
            let mut item = super::parse_payload(&text).map_err(sql)?;
            item["status"] = json!("interrupted");
            item["title"] = json!("Workspace preparation interrupted");
            item["output"] = json!(reason.unwrap_or("Interrupted before provider start"));
            item["completedAt"] = json!(now);
            item["updatedAt"] = json!(now);
            events.push(tag(Event::new(thread_id, "turn-item.updated", &now, item)));
        }
        let settle = |mut value: Value| {
            value["status"] = json!("interrupted");
            value["completedAt"] = json!(now);
            value
        };
        events.push(tag(Event::new(
            thread_id,
            "run-attempt.updated",
            &now,
            settle(attempt),
        )));
        let scope_id = str_field(&root, "checkpointScopeId").map(str::to_owned);
        events.push(tag(Event::new(
            thread_id,
            "node.updated",
            &now,
            settle(root),
        )));
        let dismissed = super::secret_request::dismiss_pending(connection, thread_id, &run, &now)?;
        events.push(tag(Event::new(
            thread_id,
            "run.updated",
            &now,
            settle(run.clone()),
        )));
        stop_remaining(&mut events)?;
        events.extend(dismissed);
        let mut effects = vec![stop_tasks];
        if let Some(scope_id) = scope_id {
            effects.push(checkpoint_capture_effect(thread_id, &run_id, &scope_id));
        }
        return Ok(Plan { events, effects });
    };
    let session = str_field(&provider_thread, "providerSessionId");
    let turn_id = str_field(&provider_turn, "id")
        .unwrap_or_default()
        .to_owned();
    let mut events = vec![tag(Event::new(
        thread_id,
        "turn-item.updated",
        &now,
        request_item,
    ))];
    stop_remaining(&mut events)?;
    events.extend(super::secret_request::dismiss_pending(
        connection, thread_id, &run, &now,
    )?);
    let mut effects = vec![stop_tasks];
    let others = match live {
        Some(live) if background || hold_queue => other_provider_interrupts(
            connection,
            command_id,
            thread_id,
            &provider_thread_id,
            &runs,
            &items,
            live,
        )?,
        _ => Vec::new(),
    };
    let ended = live.is_some_and(|live| session.is_none_or(|session| !live.contains(session)));
    if let Some(session) = session.filter(|_| !ended) {
        effects.push(interrupt_effect(
            command_id,
            thread_id,
            session,
            &provider_thread_id,
            &turn_id,
        ));
    } else {
        // Nothing is left to stop the turn or its work, so they end here.
        let none = HashSet::new();
        let settled = super::force_stop::decide_background_work_settle(
            connection,
            thread_id,
            Some(&provider_thread_id),
            &turn_id,
            Some(message),
            live.unwrap_or(&none),
        )?;
        events.extend(settled.events);
        effects.extend(settled.effects);
    }
    effects.extend(others);
    Ok(Plan { events, effects })
}

pub fn checkpoint_capture_effect(thread_id: &str, run_id: &str, scope_id: &str) -> Effect {
    Effect {
        id: format!("effect:checkpoint.capture:{run_id}"),
        command_id: format!("command:effect:checkpoint.capture:{run_id}"),
        thread_id: thread_id.to_owned(),
        request: json!({"type": "checkpoint.capture", "runId": run_id, "scopeId": scope_id}),
    }
}

/// Provider threads keep the schema's key order as fields appear over their life.
pub fn canonical_provider_thread(value: Value) -> Value {
    const KEYS: &[&str] = &[
        "id",
        "driver",
        "providerInstanceId",
        "providerSessionId",
        "appThreadId",
        "ownerNodeId",
        "nativeThreadRef",
        "nativeConversationHeadRef",
        "status",
        "firstRunOrdinal",
        "lastRunOrdinal",
        "handoffIds",
        "forkedFrom",
        "pendingBackgroundTasks",
        "contextUsage",
        "nativeMetadata",
        "goal",
        "createdAt",
        "updatedAt",
    ];
    reorder(value, KEYS)
}

/// `OrchestrationV2Run` in schema order, as Node's event encode writes it.
pub fn canonical_run(value: Value) -> Value {
    const KEYS: &[&str] = &[
        "id",
        "threadId",
        "ordinal",
        "providerInstanceId",
        "modelSelection",
        "providerThreadId",
        "userMessageId",
        "rootNodeId",
        "activeAttemptId",
        "status",
        "queuePosition",
        "queueHeld",
        "explicitQueue",
        "steerWhenReadyRunId",
        "requestedAt",
        "startedAt",
        "completedAt",
        "checkpointId",
        "contextHandoffId",
        "restartContinuationOfRunId",
        "manualContinuationOfRunId",
        "usageLimitContinuationOfRunId",
        "delegatedTaskId",
        "workStartedAt",
        "restartCancelledBackgroundWork",
        "sourcePlanRef",
        "delegatedCompletion",
        "workspacePreparation",
        "freshContext",
        "outputSchema",
    ];
    reorder(value, KEYS)
}

pub fn reorder(value: Value, keys: &[&str]) -> Value {
    let Value::Object(mut object) = value else {
        return value;
    };
    let mut ordered = Map::new();
    for key in keys {
        if let Some(entry) = object.remove(*key) {
            ordered.insert((*key).to_owned(), entry);
        }
    }
    ordered.append(&mut object);
    Value::Object(ordered)
}

/// A serde enum's wire spelling.
pub fn enum_text<T: serde::Serialize>(value: &T) -> Option<String> {
    serde_json::to_value(value)
        .ok()
        .and_then(|v| v.as_str().map(str::to_owned))
}

pub(super) fn json_error(error: serde_json::Error) -> Refusal {
    Refusal(error.to_string())
}

/// `latestExecutedRun`: the latest run that started.
pub(super) fn latest_executed_run(runs: &[Value]) -> Option<&Value> {
    runs.iter()
        .filter(|run| {
            let status = str_field(run, "status").unwrap_or_default();
            status != "queued"
                && !(status == "cancelled" && run.get("startedAt").is_none_or(Value::is_null))
        })
        .reduce(|latest, run| {
            if super::delivery::ran_after(run, latest) {
                run
            } else {
                latest
            }
        })
}

/// `markStoppedRun`: records that Stop reached a run it could not interrupt.
fn mark_stopped_run(
    connection: &Connection,
    thread_id: &str,
    run: &Value,
    reason: Option<&str>,
    cleanup: bool,
    now: &str,
    events: &mut Vec<Event>,
) -> Result<(), Refusal> {
    let (Some(root), Some(provider_thread)) = (
        str_field(run, "rootNodeId"),
        str_field(run, "providerThreadId"),
    ) else {
        return Ok(());
    };
    let run_id = str_field(run, "id").unwrap_or_default();
    let pending_request = events.iter().any(|event| {
        event.kind == "turn-item.updated"
            && str_field(&event.payload, "runId") == Some(run_id)
            && str_field(&event.payload, "type") == Some("run_interrupt_request")
    });
    if pending_request || super::steer::stop_reached(connection, thread_id, run_id)? {
        return Ok(());
    }
    let pending_items = events
        .iter()
        .filter(|event| event.kind == "turn-item.updated")
        .count();
    let ordinal = next_turn_item_ordinal(connection, thread_id)?
        + i64::try_from(pending_items).unwrap_or_default();
    let mut event = Event::new(
        thread_id,
        "turn-item.updated",
        now,
        json!({
            "id": ids::run_signal_item(run_id, "interrupt-request"),
            "threadId": thread_id,
            "runId": run_id,
            "nodeId": root,
            "providerThreadId": provider_thread,
            "providerTurnId": null,
            "nativeItemRef": null,
            "parentItemId": null,
            "ordinal": ordinal,
            "status": "completed",
            "title": "Interrupt requested",
            "startedAt": now,
            "completedAt": now,
            "updatedAt": now,
            "type": "run_interrupt_request",
            "message": reason.unwrap_or(RUN_STOPPED_BY_USER),
        }),
    )
    .run(Some(run_id))
    .node(Some(root))
    .instance(str_field(run, "providerInstanceId"));
    if cleanup {
        event = event.cleanup();
    }
    events.push(event);
    Ok(())
}

/// `thread.stop` (`dispatchThreadStop`): interrupts the live turn with the queue held, or records
/// that Stop reached the thread's last run.
pub fn decide_thread_stop(
    connection: &Connection,
    command_id: &str,
    thread_id: &str,
    reason: Option<&str>,
    stop_delegated_tasks: Option<bool>,
    live_sessions: &HashSet<String>,
) -> Result<Plan, Refusal> {
    let thread = super::mutations::load_thread(connection, thread_id)?;
    if thread.get("deletedAt").is_some_and(|d| !d.is_null()) {
        return Ok(Plan::default());
    }
    let runs = super::mutations::runs(connection, thread_id)?;
    let stop_tasks = (stop_delegated_tasks != Some(false)
        && super::mutations::owns_delegated_tasks(connection, thread_id)?)
    .then(|| Effect {
        id: format!("effect:{command_id}:delegated-tasks.stop"),
        command_id: command_id.to_owned(),
        thread_id: thread_id.to_owned(),
        request: match reason {
            Some(reason) => json!({"type": "delegated-tasks.stop", "reason": reason}),
            None => json!({"type": "delegated-tasks.stop"}),
        },
    });
    let latest_run = runs
        .iter()
        .rev()
        .find(|run| str_field(run, "status") != Some("queued"));
    let live = |run: &&Value| {
        matches!(
            str_field(run, "status"),
            Some("preparing" | "starting" | "running")
        )
    };
    let background = match latest_run {
        Some(run) => {
            let items = open_background_items(connection, thread_id, &runs)?;
            has_background_work(connection, thread_id, run, &runs, &items)?
        }
        None => false,
    };
    let target = runs
        .iter()
        .rev()
        .find(live)
        .or(if background { latest_run } else { None });
    let now = crate::time::now_iso();
    if let Some(target) = target
        && let Ok(mut plan) = decide_interrupt(
            connection,
            command_id,
            thread_id,
            str_field(target, "id"),
            reason,
            Some(live_sessions),
            true,
        )
    {
        plan.effects
            .retain(|effect| effect.request["type"] != json!("delegated-tasks.stop"));
        super::stop_tasks::cancel_idle_orphans(connection, thread_id, &now, &mut plan.events)?;
        plan.effects.extend(stop_tasks);
        return Ok(plan);
    }
    let mut events = Vec::new();
    let target_id = target.and_then(|run| str_field(run, "id"));
    let mut reached: Vec<&Value> = target.into_iter().collect();
    if let Some(executed) = latest_executed_run(&runs)
        && !live(&executed)
        && str_field(executed, "id") != target_id
    {
        reached.push(executed);
    }
    for run in reached {
        let ended = str_field(run, "id") != target_id;
        mark_stopped_run(connection, thread_id, run, reason, ended, &now, &mut events)?;
    }
    if target.is_none() {
        super::force_stop::end_stale_subagents(connection, thread_id, &mut events, &now)?;
    }
    super::mutations::hold_stopped_thread(
        connection,
        thread_id,
        command_id,
        None,
        &now,
        &mut events,
    )?;
    super::stop_tasks::cancel_idle_orphans(connection, thread_id, &now, &mut events)?;
    Ok(Plan {
        events,
        effects: stop_tasks.into_iter().collect(),
    })
}
