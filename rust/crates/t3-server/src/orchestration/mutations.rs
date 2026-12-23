//! Client thread commands outside the turn flow (`Orchestrator.ts` `dispatchThreadVisit`,
//! `dispatchThreadMutation`, `planThreadDeletion`, `dispatchThreadFork`,
//! `dispatchCheckpointRollback`, `dispatchThreadUserInputDismiss` and the queued-run commands).
//! Each decision reads the projections inside the commit's write transaction and returns the
//! events and effects Node commits for the same command.

use rusqlite::{Connection, OptionalExtension, params};
use serde_json::{Map, Value, json};

use super::engine::{Plan, Refusal};
use super::shell::decode_app_thread;
use super::sink::{Effect, Event, read_payload};
use super::{date_ms, ids, or_null, parse_payload, str_field};
use crate::time::{format_iso, normalize_iso, parse_iso};

/// `OrchestrationV2AppThread` field order: the encoded form keeps it and drops unknown keys.
const THREAD_KEYS: &[&str] = &[
    "createdBy",
    "creationSource",
    "id",
    "projectId",
    "title",
    "providerInstanceId",
    "modelSelection",
    "runtimeMode",
    "interactionMode",
    "branch",
    "worktreePath",
    "linkedPullRequest",
    "pullRequests",
    "branchPullRequest",
    "issues",
    "activeProviderThreadId",
    "historyOrigin",
    "linkOrigin",
    "delegatedFrom",
    "workflowRun",
    "handoff",
    "movedSubagentBranches",
    "lineage",
    "forkedFrom",
    "createdAt",
    "updatedAt",
    "archivedAt",
    "settledOverride",
    "settledAt",
    "unsettledAt",
    "snoozedUntil",
    "snoozedAt",
    "lastSnoozeWakeAt",
    "limitRecovery",
    "guestShare",
    "pinnedAt",
    "autoSettleDisabledAt",
    "pinOrderKey",
    "activeOrderKey",
    "activeOrderAt",
    "tags",
    "group",
    "toolOverrides",
    "lastVisitedAt",
    "opens",
    "titleRegeneration",
    "lastTitleRegeneration",
    "titleRenamed",
    "rollbackRequestId",
    "rollbackFailure",
    "rollbackUnrestored",
    "deletedAt",
];

/// Commands whose plan may be empty; any other empty plan is refused.
pub const MAY_BE_EMPTY: &[&str] = &[
    "thread.visit",
    // Closing a share again, or after it ended, is not an error.
    "thread.guest-share.close",
    "thread.group.set",
    "thread.stop",
    "queued-run.reorder",
    "thread.pull-request-watch.checks-reopen",
];

pub const NO_EVENTS: &str = "Command produced no domain events.";

fn sql(error: rusqlite::Error) -> Refusal {
    Refusal(error.to_string())
}

fn refuse<T>(message: impl Into<String>) -> Result<T, Refusal> {
    Err(Refusal(message.into()))
}

/// A decoded command: field access by key.
pub struct Cmd<'a> {
    pub value: &'a Value,
    pub id: &'a str,
    pub kind: &'a str,
    pub thread_id: &'a str,
}

impl<'a> Cmd<'a> {
    pub fn new(value: &'a Value, thread_id: &'a str) -> Self {
        Self {
            value,
            id: str_field(value, "commandId").unwrap_or_default(),
            kind: str_field(value, "type").unwrap_or_default(),
            thread_id,
        }
    }

    pub fn str(&self, key: &str) -> Option<&'a str> {
        str_field(self.value, key)
    }

    fn get(&self, key: &str) -> Option<&'a Value> {
        self.value.get(key)
    }

    pub fn bool(&self, key: &str) -> Option<bool> {
        self.value.get(key).and_then(Value::as_bool)
    }

    fn effect(&self, suffix: &str, request: Value) -> Effect {
        Effect {
            id: format!("effect:{}:{suffix}", self.id),
            command_id: self.id.to_owned(),
            thread_id: self.thread_id.to_owned(),
            request,
        }
    }
}

/// The encoded thread: schema key order, unknown keys dropped.
pub fn canonical_thread(value: Value) -> Value {
    let Value::Object(mut object) = value else {
        return value;
    };
    let mut ordered = Map::new();
    for key in THREAD_KEYS {
        if let Some(entry) = object.remove(*key) {
            ordered.insert((*key).to_owned(), entry);
        }
    }
    Value::Object(ordered)
}

/// `ProjectionStore.getThread`: the decoded thread row.
pub fn load_thread(connection: &Connection, thread_id: &str) -> Result<Value, Refusal> {
    let mut thread = read_payload(
        connection,
        "orchestration_v2_projection_threads",
        "thread_id",
        thread_id,
    )
    .map_err(sql)?
    .ok_or_else(|| {
        Refusal(format!(
            "No orchestration projection exists for thread {thread_id}."
        ))
    })?;
    decode_app_thread(&mut thread);
    Ok(canonical_thread(thread))
}

fn is_null(value: &Value, key: &str) -> bool {
    value.get(key).is_none_or(Value::is_null)
}

fn thread_event(thread_id: &str, kind: &'static str, now: &str, thread: Value) -> Event {
    let instance = str_field(&thread, "providerInstanceId").map(str::to_owned);
    Event::new(thread_id, kind, now, canonical_thread(thread)).instance(instance.as_deref())
}

fn rows(connection: &Connection, query: &str, thread_id: &str) -> Result<Vec<Value>, Refusal> {
    let mut statement = connection.prepare(query).map_err(sql)?;
    let texts = statement
        .query_map([thread_id], |row| row.get::<_, String>(0))
        .map_err(sql)?
        .collect::<rusqlite::Result<Vec<_>>>()
        .map_err(sql)?;
    texts
        .iter()
        .map(|text| parse_payload(text).map_err(sql))
        .collect()
}

pub fn runs(connection: &Connection, thread_id: &str) -> Result<Vec<Value>, Refusal> {
    rows(
        connection,
        "SELECT payload_json FROM orchestration_v2_projection_runs WHERE thread_id = ?1
         ORDER BY ordinal",
        thread_id,
    )
}

fn pending_requests(connection: &Connection, thread_id: &str) -> Result<Vec<Value>, Refusal> {
    rows(
        connection,
        "SELECT payload_json FROM orchestration_v2_projection_runtime_requests
         WHERE thread_id = ?1 AND status = 'pending' ORDER BY created_at, runtime_request_id",
        thread_id,
    )
}

fn run_status(run: &Value) -> &str {
    str_field(run, "status").unwrap_or_default()
}

pub fn is_active_run(run: &Value) -> bool {
    matches!(
        run_status(run),
        "preparing" | "starting" | "running" | "waiting"
    )
}

/// The thread's provider sessions that are still bound to it.
fn live_sessions(connection: &Connection, thread_id: &str) -> Result<Vec<Value>, Refusal> {
    Ok(rows(
        connection,
        "SELECT s.payload_json FROM orchestration_v2_projection_provider_sessions s
         JOIN orchestration_v2_projection_provider_session_bindings b
           ON b.provider_session_id = s.provider_session_id
         WHERE b.thread_id = ?1 ORDER BY s.provider_session_id",
        thread_id,
    )?
    .into_iter()
    .filter(|session| !matches!(str_field(session, "status"), Some("stopped" | "error")))
    .collect())
}

fn detach_events(
    cmd: &Cmd<'_>,
    sessions: &[Value],
    now: &str,
    reason: &str,
    revoke: bool,
) -> (Vec<Event>, Vec<Effect>) {
    let mut events = Vec::new();
    let mut effects = Vec::new();
    for session in sessions {
        let id = str_field(session, "id").unwrap_or_default();
        events.push(
            Event::new(
                cmd.thread_id,
                "provider-session.detached",
                now,
                json!({"providerSessionId": id, "detachedAt": now, "reason": reason}),
            )
            .driver(str_field(session, "driver"))
            .instance(str_field(session, "providerInstanceId")),
        );
        let mut request = json!({
            "type": "provider-session.detach",
            "providerSessionId": id,
            "detail": reason,
        });
        if revoke {
            request["revokeMcpCredential"] = json!(true);
        }
        effects.push(cmd.effect(&format!("provider-session.detach:{id}"), request));
    }
    (events, effects)
}

/// `withPullRequestWatch(link, undefined)`: an active watch becomes the link's ended watch.
fn without_watch(link: &Value) -> Value {
    let mut link = link.clone();
    if let Value::Object(object) = &mut link {
        let previous = object.remove("watch");
        let ended = object.remove("endedWatch");
        if let Some(ended) = previous.or(ended) {
            object.insert("endedWatch".into(), ended);
        }
    }
    link
}

fn without_watches(thread: &Value) -> Option<Value> {
    thread
        .get("pullRequests")
        .and_then(Value::as_array)
        .map(|links| Value::Array(links.iter().map(without_watch).collect()))
}

fn set_or_remove(thread: &mut Value, key: &str, value: Option<Value>) {
    match value {
        Some(value) => thread[key] = value,
        None => {
            if let Value::Object(object) = thread {
                object.remove(key);
            }
        }
    }
}

// ---------------------------------------------------------------------------------------------
// thread.visit

/// `dispatchThreadVisit`: moves the read watermark and, for an open, the open stats. The event
/// carries only the read state; the projection merges it into the thread.
pub fn decide_visit(connection: &Connection, cmd: &Cmd<'_>, now: &str) -> Result<Plan, Refusal> {
    let thread = load_thread(connection, cmd.thread_id)?;
    if !is_null(&thread, "deletedAt") {
        return refuse(format!("Thread {} is deleted.", cmd.thread_id));
    }
    let raw = cmd.str("visitedAt").unwrap_or_default();
    let Some(visited_ms) = parse_iso(raw) else {
        return refuse(format!(
            "Thread {} visit time {raw} is not a valid timestamp.",
            cmd.thread_id
        ));
    };
    let moves_forward = date_ms(&thread, "lastVisitedAt").is_none_or(|last| visited_ms > last);
    let opens = (cmd.bool("opened") == Some(true)).then(|| {
        let previous = thread.get("opens").filter(|opens| opens.is_object());
        super::opens::record_thread_open(
            previous,
            parse_iso(now).unwrap_or_default(),
            cmd.str("searchQuery"),
        )
    });
    if !moves_forward && opens.is_none() {
        return Ok(Plan::default());
    }
    let mut payload = json!({
        "lastVisitedAt": if moves_forward { json!(format_iso(visited_ms)) } else { or_null(&thread, "lastVisitedAt") },
    });
    if let Some(opens) = opens {
        payload["opens"] = opens;
    }
    Ok(Plan {
        events: vec![
            Event::new(cmd.thread_id, "thread.visit-recorded", now, payload)
                .instance(str_field(&thread, "providerInstanceId")),
        ],
        effects: Vec::new(),
    })
}

/// `applyOrchestrationV2ThreadVisit`.
pub fn apply_visit(thread: &mut Value, visit: &Value) {
    thread["lastVisitedAt"] = or_null(visit, "lastVisitedAt");
    if let Some(opens) = visit.get("opens") {
        thread["opens"] = opens.clone();
    }
}

// ---------------------------------------------------------------------------------------------
// thread.user-input.dismiss and the cancel answer settle sends for message-mode questions

fn request_item(
    connection: &Connection,
    thread_id: &str,
    node_id: &str,
    request_id: &str,
) -> Result<Option<Value>, Refusal> {
    let text: Option<String> = connection
        .query_row(
            "SELECT payload_json FROM orchestration_v2_projection_turn_items
             WHERE thread_id = ?1 AND node_id = ?2 AND type IN ('approval_request', 'user_input_request')
               AND json_extract(payload_json, '$.requestId') = ?3
             ORDER BY ordinal LIMIT 1",
            params![thread_id, node_id, request_id],
            |row| row.get(0),
        )
        .optional()
        .map_err(sql)?;
    text.map(|text| parse_payload(&text).map_err(sql))
        .transpose()
}

/// `dispatchRuntimeRequestRespond` with `decision: "cancel"` for a question answered in the
/// conversation (`responseCapability.type === "message"`): no provider delivery.
fn cancel_message_request(
    connection: &Connection,
    thread_id: &str,
    request: &Value,
    now: &str,
) -> Result<Vec<Event>, Refusal> {
    let node_id = str_field(request, "nodeId").unwrap_or_default().to_owned();
    let node = read_payload(
        connection,
        "orchestration_v2_projection_nodes",
        "node_id",
        &node_id,
    )
    .map_err(sql)?;
    let run_id = node
        .as_ref()
        .and_then(|node| str_field(node, "runId"))
        .map(str::to_owned);
    let item = request_item(
        connection,
        thread_id,
        &node_id,
        str_field(request, "id").unwrap_or_default(),
    )?
    .filter(|item| str_field(item, "type") == Some("user_input_request"));
    let mut resolved = request.clone();
    resolved["status"] = json!("resolved");
    resolved["resolvedAt"] = json!(now);
    resolved["decision"] = json!("cancel");
    let mut events = vec![
        Event::new(thread_id, "runtime-request.updated", now, resolved)
            .run(run_id.as_deref())
            .node(Some(&node_id)),
    ];
    if let Some(mut node) = node {
        node["status"] = json!("cancelled");
        node["completedAt"] = json!(now);
        events.push(
            Event::new(thread_id, "node.updated", now, node)
                .run(run_id.as_deref())
                .node(Some(&node_id)),
        );
    }
    if let Some(mut item) = item {
        let item_run = str_field(&item, "runId").map(str::to_owned);
        let item_node = str_field(&item, "nodeId").map(str::to_owned);
        item["status"] = json!("cancelled");
        item["completedAt"] = json!(now);
        item["updatedAt"] = json!(now);
        events.push(
            Event::new(thread_id, "turn-item.updated", now, item)
                .run(item_run.as_deref())
                .node(item_node.as_deref()),
        );
    }
    Ok(events)
}

pub fn decide_dismiss(connection: &Connection, cmd: &Cmd<'_>, now: &str) -> Result<Plan, Refusal> {
    let request = read_payload(
        connection,
        "orchestration_v2_projection_runtime_requests",
        "runtime_request_id",
        cmd.str("requestId").unwrap_or_default(),
    )
    .map_err(sql)?
    .filter(|request| {
        str_field(request, "status") == Some("pending")
            && str_field(request, "threadId").is_none_or(|t| t == cmd.thread_id)
    });
    let Some(request) = request else {
        return refuse("This question has already been answered.");
    };
    if str_field(&request, "kind") != Some("user_input")
        || str_field(&request["responseCapability"], "type") != Some("message")
    {
        return refuse("This question needs an answer. Answer it or stop the turn.");
    }
    Ok(Plan {
        events: cancel_message_request(connection, cmd.thread_id, &request, now)?,
        effects: Vec::new(),
    })
}

// ---------------------------------------------------------------------------------------------
// The thread mutation family

/// `presentedShellRunId`'s `completed_at`: the run the shell presents as the thread's latest.
fn latest_run_completed_at(
    connection: &Connection,
    thread_id: &str,
) -> Result<Option<String>, Refusal> {
    let runs = runs(connection, thread_id)?;
    let mut presented: Option<&Value> = None;
    for run in runs.iter().rev() {
        if run_status(run) == "queued" && run.get("queueHeld") == Some(&json!(true)) {
            continue;
        }
        if run_status(run) == "cancelled"
            && is_null(run, "startedAt")
            && !is_null(run, "completedAt")
        {
            let completed = date_ms(run, "completedAt").unwrap_or_default();
            let ordinal = run["ordinal"].as_i64().unwrap_or_default();
            let covered = runs.iter().any(|earlier| {
                earlier["ordinal"].as_i64().unwrap_or_default() < ordinal
                    && run_status(earlier) != "queued"
                    && date_ms(earlier, "completedAt").is_none_or(|at| at >= completed)
            });
            if covered {
                continue;
            }
        }
        presented = Some(run);
        break;
    }
    Ok(presented.and_then(|run| str_field(run, "completedAt").map(normalize_iso)))
}

fn tool_switches_equal(left: Option<&Value>, right: Option<&Value>) -> bool {
    let empty = Map::new();
    let left = left.and_then(Value::as_object).unwrap_or(&empty);
    let right = right.and_then(Value::as_object).unwrap_or(&empty);
    left.len() == right.len() && left.iter().all(|(key, on)| right.get(key) == Some(on))
}

fn tool_overrides_equal(left: Option<&Value>, right: Option<&Value>) -> bool {
    let field = |value: Option<&Value>, key: &str| value.and_then(|v| v.get(key)).cloned();
    tool_switches_equal(
        field(left, "mcpServers").as_ref(),
        field(right, "mcpServers").as_ref(),
    ) && tool_switches_equal(
        field(left, "skills").as_ref(),
        field(right, "skills").as_ref(),
    )
}

/// `getWorkspaceMoveBlocker`'s answers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MoveBlocker {
    UnfinishedWork,
    CheckpointCapture,
}

impl MoveBlocker {
    pub fn message(self) -> &'static str {
        match self {
            Self::UnfinishedWork => "Finish or stop the thread's current work before moving it.",
            Self::CheckpointCapture => {
                "This thread is still saving a checkpoint. Try again after it finishes."
            }
        }
    }
}

/// `getWorkspaceMoveBlocker`.
pub fn workspace_move_blocker(
    connection: &Connection,
    thread_id: &str,
) -> Result<Option<MoveBlocker>, Refusal> {
    Ok(if unfinished_work(connection, thread_id)? {
        Some(MoveBlocker::UnfinishedWork)
    } else {
        unsettled_capture(connection, thread_id)?.then_some(MoveBlocker::CheckpointCapture)
    })
}

/// `hasUnsettledCheckpointCapture`.
pub fn unsettled_capture(connection: &Connection, thread_id: &str) -> Result<bool, Refusal> {
    connection
        .query_row(
            "SELECT EXISTS (SELECT 1 FROM orchestration_v2_effect_outbox
             WHERE thread_id = ?1 AND status IN ('pending', 'running')
               AND effect_type = 'checkpoint.capture')",
            [thread_id],
            |row| row.get(0),
        )
        .map_err(sql)
}

/// `refuseMovedThread`.
pub fn refuse_moved(thread: &Value) -> Result<(), Refusal> {
    let label = str_field(&thread["handoff"], "label").unwrap_or_default();
    match str_field(&thread["handoff"], "state") {
        Some("departed") => refuse(format!("This thread moved to {label}. Continue it there.")),
        Some("departing") => refuse(format!("This thread is moving to {label}.")),
        _ => Ok(()),
    }
}

/// `thread.workspace.move`'s checks; the answer is whether the thread's folder changes.
fn check_workspace_move(
    connection: &Connection,
    cmd: &Cmd<'_>,
    thread: &Value,
) -> Result<bool, Refusal> {
    refuse_moved(thread)?;
    let handoff = &thread["handoff"];
    let worktree = or_null(thread, "worktreePath");
    if thread["projectId"] != or_null(cmd.value, "expectedProjectId")
        || worktree != or_null(cmd.value, "expectedWorktreePath")
    {
        return refuse("The thread's workspace changed. Try again.");
    }
    if !is_null(thread, "archivedAt") || thread["lineage"]["relationshipToParent"] == "subagent" {
        return refuse("Only active threads outside a subagent session can change workspace.");
    }
    if str_field(handoff, "state") == Some("pending") {
        return refuse("Cancel the current machine move before changing workspace.");
    }
    if let Some(blocker) = workspace_move_blocker(connection, cmd.thread_id)? {
        return refuse(blocker.message());
    }
    let project_id = cmd.str("projectId").unwrap_or_default();
    let Some(target) = super::runtime::read_project_row(connection, project_id)
        .map_err(sql)?
        .filter(|project| project["deletedAt"].is_null() && project["archivedAt"].is_null())
    else {
        return refuse("The destination project is unavailable.");
    };
    let cwd = cmd
        .str("worktreePath")
        .or_else(|| str_field(&target, "workspaceRoot"))
        .unwrap_or_default();
    if !std::path::Path::new(cwd).is_dir() {
        return refuse(format!("The destination directory is unavailable: {cwd}"));
    }
    Ok(thread["projectId"] != project_id || worktree != or_null(cmd.value, "worktreePath"))
}

/// `dispatchThreadProjectAdoptFolder`: the thread joins the project that took over its folder.
pub fn decide_adopt_folder(
    connection: &Connection,
    cmd: &Cmd<'_>,
    now: &str,
) -> Result<Plan, Refusal> {
    let tid = cmd.thread_id;
    let mut thread = load_thread(connection, tid)?;
    if !is_null(&thread, "deletedAt") {
        return refuse(format!("Thread {tid} is deleted."));
    }
    if unfinished_work(connection, tid)? {
        return refuse(format!(
            "Thread {tid} still has work in progress. Finish or stop it first."
        ));
    }
    let project_id = cmd.str("projectId").unwrap_or_default();
    let read = |id: &str| super::runtime::read_project_row(connection, id).map_err(sql);
    let Some(target) = read(project_id)?.filter(|project| project["deletedAt"].is_null()) else {
        return refuse(format!(
            "Thread {tid} cannot move to missing project {project_id}."
        ));
    };
    let current = read(str_field(&thread, "projectId").unwrap_or_default())?;
    // The thread always lands in the project root, so the move must not change its folder.
    let cwd = str_field(&thread, "worktreePath")
        .or_else(|| str_field(current.as_ref()?, "workspaceRoot"));
    let root = str_field(&target, "workspaceRoot");
    if cwd != root {
        return refuse(format!(
            "Thread {tid} does not work in {}.",
            root.unwrap_or_default()
        ));
    }
    thread["projectId"] = json!(project_id);
    thread["worktreePath"] = Value::Null;
    thread["updatedAt"] = json!(now);
    Ok(Plan {
        events: vec![thread_event(tid, "thread.metadata-updated", now, thread)],
        effects: Vec::new(),
    })
}

pub fn unfinished_work(connection: &Connection, thread_id: &str) -> Result<bool, Refusal> {
    Ok(runs(connection, thread_id)?.iter().any(|run| {
        !matches!(
            run_status(run),
            "completed" | "failed" | "cancelled" | "interrupted" | "rolled_back"
        )
    }) || !pending_requests(connection, thread_id)?.is_empty())
}

/// `snoozeBlocker`.
fn snooze_blocker(
    connection: &Connection,
    thread_id: &str,
) -> Result<Option<&'static str>, Refusal> {
    if pending_requests(connection, thread_id)?
        .iter()
        .any(|request| str_field(request, "kind") != Some("user_input"))
    {
        return Ok(Some("has a pending approval"));
    }
    for run in runs(connection, thread_id)?
        .iter()
        .filter(|run| run_status(run) == "queued")
    {
        let message = read_payload(
            connection,
            "orchestration_v2_projection_messages",
            "message_id",
            str_field(run, "userMessageId").unwrap_or_default(),
        )
        .map_err(sql)?;
        let automatic = message.as_ref().is_some_and(|message| {
            message.get("notification").is_some()
                || message.get("delegatedCompletion").is_some()
                || message.get("scheduledTaskId").is_some()
        });
        if !automatic {
            return Ok(Some("has a queued run"));
        }
    }
    Ok(None)
}

fn group_equal(left: Option<&Value>, right: Option<&Value>) -> bool {
    let id = |value: Option<&Value>| value.and_then(|v| v.get("id")).cloned();
    let name = |value: Option<&Value>| value.and_then(|v| v.get("name")).cloned();
    id(left) == id(right) && name(left) == name(right)
}

/// Normalized pull request identity: forges compare host and repository case-insensitively.
fn pr_key(link: &Value) -> (String, String, i64) {
    (
        str_field(link, "host")
            .unwrap_or_default()
            .trim()
            .to_lowercase(),
        str_field(link, "repository")
            .unwrap_or_default()
            .trim()
            .to_lowercase(),
        link["number"].as_i64().unwrap_or_default(),
    )
}

#[allow(clippy::too_many_lines)]
fn pull_request_links(cmd: &Cmd<'_>, thread: &Value, now: &str) -> Result<Option<Value>, Refusal> {
    if !is_null(thread, "linkedPullRequest") || !is_null(thread, "branchPullRequest") {
        return refuse(format!(
            "{} on a thread with a branch pull request is not supported by this server yet.",
            cmd.kind
        ));
    }
    let key = pr_key(cmd.value);
    let links: Vec<Value> = thread
        .get("pullRequests")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let existing = links.iter().position(|link| pr_key(link) == key);
    let pull_requests = if cmd.kind == "thread.pull-request.link" {
        let source = cmd.str("source").unwrap_or_default();
        let undismisses = existing.is_some_and(|i| {
            str_field(&links[i], "source") == Some("stack-dismissed")
                && source != "stack"
                && source != "stack-dismissed"
        });
        if existing.is_some() && !undismisses {
            return Ok(None);
        }
        let url = cmd.str("url").unwrap_or_default();
        if existing.is_none()
            && links.iter().any(|link| {
                str_field(link, "source") != Some("stack-dismissed")
                    && str_field(link, "url") == Some(url)
            })
        {
            return Ok(None);
        }
        let link = match existing {
            Some(index) => {
                let mut link = links[index].clone();
                link["source"] = json!(source);
                link["url"] = json!(url);
                if let Some(web) = cmd.get("repositoryWebUrl") {
                    link["repositoryWebUrl"] = web.clone();
                }
                link
            }
            None => {
                let mut link = json!({
                    "host": key.0,
                    "repository": key.1,
                    "number": key.2,
                    "url": url,
                });
                if let Some(web) = cmd.get("repositoryWebUrl") {
                    link["repositoryWebUrl"] = web.clone();
                }
                link["source"] = json!(source);
                link["linkedAt"] = json!(now);
                link["snapshot"] = Value::Null;
                link["stack"] = Value::Null;
                link
            }
        };
        let mut next: Vec<Value> = links
            .iter()
            .filter(|entry| pr_key(entry) != key)
            .cloned()
            .collect();
        next.push(link);
        next
    } else {
        let Some(index) = existing else {
            return Ok(None);
        };
        let link = &links[index];
        let keeps_tombstone = str_field(link, "source") == Some("stack")
            || !is_null(link, "stack")
            || links.iter().any(|other| {
                str_field(other, "source") == Some("stack-dismissed") && pr_key(other) == key
            })
            || links.iter().any(|other| {
                let other_key = pr_key(other);
                other_key.0 == key.0
                    && other_key.1 == key.1
                    && other["stack"]["layers"]
                        .as_array()
                        .is_some_and(|layers| layers.iter().any(|l| l["number"] == json!(key.2)))
            });
        links
            .iter()
            .enumerate()
            .filter(|(i, other)| *i == index || pr_key(other) != key)
            .flat_map(|(i, other)| {
                if i != index {
                    vec![other.clone()]
                } else if keeps_tombstone {
                    let mut tombstone = without_watch(other);
                    tombstone["source"] = json!("stack-dismissed");
                    vec![tombstone]
                } else {
                    Vec::new()
                }
            })
            .collect()
    };
    let mut next = thread.clone();
    next["pullRequests"] = Value::Array(pull_requests);
    next["linkedPullRequest"] = Value::Null;
    next["updatedAt"] = json!(now);
    Ok(Some(next))
}

fn issue_key(link: &Value) -> String {
    format!(
        "{}\u{0}{}\u{0}{}\u{0}{}",
        str_field(link, "tracker").unwrap_or_default(),
        str_field(link, "host")
            .unwrap_or_default()
            .trim()
            .to_lowercase(),
        str_field(link, "scope")
            .unwrap_or_default()
            .trim()
            .to_lowercase(),
        str_field(link, "key").unwrap_or_default().trim()
    )
}

/// Archive cancels the work that has not reached the provider: queued and preparing runs, their
/// attempts, nodes and workspace preparation, and pending questions.
fn archive_cancellations(
    connection: &Connection,
    thread_id: &str,
    now: &str,
) -> Result<Vec<Event>, Refusal> {
    let runs = runs(connection, thread_id)?;
    let cancelled: Vec<&Value> = runs
        .iter()
        .filter(|run| matches!(run_status(run), "queued" | "preparing"))
        .collect();
    let ids: Vec<&str> = cancelled
        .iter()
        .filter_map(|run| str_field(run, "id"))
        .collect();
    let mut events = Vec::new();
    let cancel = |mut value: Value| {
        value["status"] = json!("cancelled");
        value["completedAt"] = json!(now);
        value
    };
    for run in &cancelled {
        let mut payload = (*run).clone();
        payload["status"] = json!("cancelled");
        payload["queuePosition"] = Value::Null;
        payload["completedAt"] = json!(now);
        events.push(
            Event::new(thread_id, "run.updated", now, payload)
                .run(str_field(run, "id"))
                .instance(str_field(run, "providerInstanceId")),
        );
    }
    for run in cancelled
        .iter()
        .filter(|run| run_status(run) == "preparing")
    {
        let run_id = str_field(run, "id").unwrap_or_default();
        for mut item in rows(
            connection,
            "SELECT payload_json FROM orchestration_v2_projection_turn_items
             WHERE run_id = ?1 AND type = 'command_execution' ORDER BY ordinal",
            run_id,
        )? {
            if str_field(&item, "input") != Some("Preparing workspace")
                || str_field(&item, "status") != Some("running")
            {
                continue;
            }
            let node = str_field(&item, "nodeId").map(str::to_owned);
            item["status"] = json!("cancelled");
            item["title"] = json!("Workspace preparation cancelled");
            item["completedAt"] = json!(now);
            item["updatedAt"] = json!(now);
            events.push(
                Event::new(thread_id, "turn-item.updated", now, item)
                    .run(Some(run_id))
                    .node(node.as_deref())
                    .instance(str_field(run, "providerInstanceId")),
            );
            break;
        }
    }
    let instance_of = |run_id: &str| {
        cancelled
            .iter()
            .find(|run| str_field(run, "id") == Some(run_id))
            .and_then(|run| str_field(run, "providerInstanceId"))
            .map(str::to_owned)
    };
    for attempt in rows(
        connection,
        "SELECT payload_json FROM orchestration_v2_projection_run_attempts WHERE thread_id = ?1
         ORDER BY run_id, attempt_ordinal",
        thread_id,
    )? {
        let run_id = str_field(&attempt, "runId").unwrap_or_default().to_owned();
        if !ids.contains(&run_id.as_str())
            || !matches!(str_field(&attempt, "status"), Some("pending" | "running"))
        {
            continue;
        }
        let node = str_field(&attempt, "rootNodeId").map(str::to_owned);
        events.push(
            Event::new(thread_id, "run-attempt.updated", now, cancel(attempt))
                .run(Some(&run_id))
                .node(node.as_deref())
                .instance(instance_of(&run_id).as_deref()),
        );
    }
    let nodes = rows(
        connection,
        "SELECT payload_json FROM orchestration_v2_projection_nodes WHERE thread_id = ?1
         ORDER BY node_id",
        thread_id,
    )?;
    let live = |node: &Value| {
        matches!(
            str_field(node, "status"),
            Some("pending" | "running" | "waiting")
        )
    };
    for node in nodes
        .iter()
        .filter(|node| str_field(node, "runId").is_some_and(|run| ids.contains(&run)) && live(node))
    {
        let run_id = str_field(node, "runId").unwrap_or_default().to_owned();
        let node_id = str_field(node, "id").map(str::to_owned);
        events.push(
            Event::new(thread_id, "node.updated", now, cancel(node.clone()))
                .run(Some(&run_id))
                .node(node_id.as_deref())
                .instance(instance_of(&run_id).as_deref()),
        );
    }
    let pending = pending_requests(connection, thread_id)?;
    for request in &pending {
        let mut payload = request.clone();
        payload["status"] = json!("cancelled");
        payload["responseCapability"] =
            json!({"type": "not_resumable", "reason": "The thread was archived."});
        payload["resolvedAt"] = json!(now);
        events.push(
            Event::new(thread_id, "runtime-request.updated", now, payload)
                .node(str_field(request, "nodeId")),
        );
    }
    let request_nodes: Vec<&str> = pending
        .iter()
        .filter_map(|r| str_field(r, "nodeId"))
        .collect();
    for node in nodes.iter().filter(|node| {
        str_field(node, "id").is_some_and(|id| request_nodes.contains(&id))
            && str_field(node, "runId").is_none_or(|run| !ids.contains(&run))
            && live(node)
    }) {
        events.push(
            Event::new(thread_id, "node.updated", now, cancel(node.clone()))
                .run(str_field(node, "runId"))
                .node(str_field(node, "id")),
        );
    }
    for request in &pending {
        let request_id = str_field(request, "id").unwrap_or_default();
        let items = rows(
            connection,
            "SELECT payload_json FROM orchestration_v2_projection_turn_items
             WHERE thread_id = ?1 AND type IN ('approval_request', 'user_input_request')
             ORDER BY ordinal",
            thread_id,
        )?;
        for mut item in items {
            if str_field(&item, "requestId") != Some(request_id) || !live(&item) {
                continue;
            }
            let run = str_field(&item, "runId").map(str::to_owned);
            let node = str_field(&item, "nodeId").map(str::to_owned);
            item["status"] = json!("cancelled");
            item["completedAt"] = json!(now);
            item["updatedAt"] = json!(now);
            events.push(
                Event::new(thread_id, "turn-item.updated", now, item)
                    .run(run.as_deref())
                    .node(node.as_deref()),
            );
        }
    }
    Ok(events)
}

/// `dispatchThreadMutation` for the organization, read-state, rename and link commands.
#[allow(clippy::too_many_lines, clippy::cognitive_complexity)]
pub fn decide_thread_mutation(
    connection: &Connection,
    cmd: &Cmd<'_>,
    settings: &Map<String, Value>,
    now: &str,
) -> Result<Plan, Refusal> {
    decide_thread_mutation_with(connection, cmd, settings, now, &[])
}

/// [`decide_thread_mutation`] knowing which provider sessions still run background work.
#[allow(clippy::too_many_lines, clippy::cognitive_complexity)]
pub fn decide_thread_mutation_with(
    connection: &Connection,
    cmd: &Cmd<'_>,
    settings: &Map<String, Value>,
    now: &str,
    busy_sessions: &[String],
) -> Result<Plan, Refusal> {
    let tid = cmd.thread_id;
    let thread = load_thread(connection, tid)?;
    let now_ms = parse_iso(now).unwrap_or_default();
    if !is_null(&thread, "deletedAt") {
        return refuse(format!("Thread {tid} is deleted."));
    }
    let archived = !is_null(&thread, "archivedAt");
    if cmd.kind == "thread.group.set" {
        if settings.get("threadGroupsEnabled") != Some(&json!(true)) {
            return refuse(
                "Thread groups is off on this machine. Turn it on in its Settings → Labs.",
            );
        }
        if let Some(expected) = cmd.get("expectedGroup")
            && !group_equal(Some(expected).filter(|g| !g.is_null()), thread.get("group"))
        {
            return refuse("The thread group changed. Review its membership and try again.");
        }
        if group_equal(
            cmd.get("group").filter(|g| !g.is_null()),
            thread.get("group").filter(|g| !g.is_null()),
        ) {
            return Ok(Plan::default());
        }
    }
    if cmd.kind == "thread.metadata.update" {
        for unsupported in ["limitRecovery", "linkedPullRequest"] {
            if cmd.get(unsupported).is_some() {
                return refuse(format!(
                    "thread.metadata.update with {unsupported} is not supported by this server yet."
                ));
            }
        }
        if let Some(expected) = cmd.get("expectedWorktreePath")
            && *expected != or_null(&thread, "worktreePath")
        {
            return refuse(format!(
                "Thread {tid} worktree changed before the metadata update could be applied."
            ));
        }
        if let Some(expected) = cmd.get("expectedBranch")
            && *expected != or_null(&thread, "branch")
        {
            return refuse(format!(
                "Thread {tid} branch changed before the metadata update could be applied."
            ));
        }
        if cmd.bool("expectedEmpty") == Some(true) {
            let messages: i64 = connection
                .query_row(
                    "SELECT COUNT(*) FROM orchestration_v2_projection_messages WHERE thread_id = ?1",
                    [tid],
                    |row| row.get(0),
                )
                .map_err(sql)?;
            if messages > 0 || !runs(connection, tid)?.is_empty() {
                return refuse(format!("Thread {tid} is no longer empty."));
            }
        }
    }
    if cmd.kind == "thread.archive" && archived {
        return refuse(format!("Thread {tid} is already archived."));
    }
    if cmd.kind == "thread.archive" && has_running_tasks(connection, tid)? {
        return refuse(format!(
            "Thread {tid} has running delegated tasks. Wait for them or cancel them before archiving."
        ));
    }
    if cmd.kind == "thread.unarchive" && !archived {
        return refuse(format!("Thread {tid} is not archived."));
    }
    if matches!(
        cmd.kind,
        "thread.settle"
            | "thread.unsettle"
            | "thread.snooze"
            | "thread.unsnooze"
            | "thread.auto-settle.set"
            | "thread.pin"
            | "thread.unpin"
            | "thread.pin.reorder"
            | "thread.active.reorder"
    ) && archived
    {
        return refuse(format!("Thread {tid} is archived."));
    }
    if cmd.kind == "thread.pin.reorder" && is_null(&thread, "pinnedAt") {
        return refuse(format!(
            "Thread {tid} is not pinned and cannot be reordered."
        ));
    }
    if cmd.kind == "thread.active.reorder"
        && (!is_null(&thread, "pinnedAt")
            || str_field(&thread, "settledOverride") == Some("settled"))
    {
        return refuse(format!(
            "Thread {tid} is not active and cannot be reordered."
        ));
    }
    let mut events = Vec::new();
    let mut effects = Vec::new();
    if cmd.kind == "thread.settle" {
        let all_runs = runs(connection, tid)?;
        if let Some(expected) = cmd.str("expectedLatestRunId")
            && all_runs
                .iter()
                .max_by_key(|run| run["ordinal"].as_i64())
                .and_then(|run| str_field(run, "id"))
                != Some(expected)
        {
            return refuse("The thread received another run before settlement.");
        }
        let running = all_runs.iter().any(|run| {
            matches!(
                run_status(run),
                "preparing" | "starting" | "running" | "waiting"
            )
        });
        let mut automatic = Vec::new();
        let mut queued = false;
        for run in all_runs.iter().filter(|run| run_status(run) == "queued") {
            let message = super::delivery::message_by_id(
                connection,
                str_field(run, "userMessageId").unwrap_or_default(),
            )?;
            if message.is_some_and(|message| sent_automatically(&message)) {
                automatic.push(run);
            } else {
                queued = true;
            }
        }
        let pending = pending_requests(connection, tid)?;
        let blocking = pending.iter().any(|request| {
            str_field(request, "kind") != Some("user_input")
                || str_field(&request["responseCapability"], "type") != Some("message")
        });
        let blocker = if blocking {
            Some("is waiting on an approval or question. Answer it before settling.")
        } else if running {
            Some("is still running. Stop it before settling.")
        } else if queued {
            Some("has a queued message. Send it or remove it from the queue before settling.")
        } else {
            None
        };
        if let Some(blocker) = blocker {
            return refuse(format!("Thread {tid} {blocker}"));
        }
        for request in &pending {
            events.extend(cancel_message_request(connection, tid, request, now)?);
        }
        for run in automatic {
            cancel_queued(
                connection,
                tid,
                run,
                CancelledWake::Cohort,
                now,
                &mut events,
            )?;
        }
    }
    let workspace_changed = match cmd.kind {
        "thread.workspace.move" => check_workspace_move(connection, cmd, &thread)?,
        "thread.metadata.update" => cmd
            .get("worktreePath")
            .is_some_and(|path| *path != or_null(&thread, "worktreePath")),
        _ => false,
    };
    let tool_overrides_changed = cmd.kind == "thread.tool-overrides.set"
        && !tool_overrides_equal(cmd.get("toolOverrides"), thread.get("toolOverrides"));
    let mut selection_sessions = Vec::new();
    if matches!(cmd.kind, "thread.model-selection.set" | "provider.switch") {
        let target = cmd.get("modelSelection").cloned().unwrap_or(Value::Null);
        let instance = str_field(&target, "instanceId").unwrap_or_default();
        let current = str_field(&thread["modelSelection"], "instanceId").unwrap_or_default();
        let instance_changed = instance != current;
        selection_sessions = if instance_changed {
            // `ProviderSwitchService.plan`: another instance never continues this one's native
            // thread (its continuation key names the instance), so the next turn starts a session
            // of its own with a handoff and every other instance's session is released.
            let target_meta = super::provider_gate::adapter(settings, instance)?;
            if target_meta["enabled"] != json!(true) {
                return refuse("The target provider instance is unavailable.");
            }
            live_sessions(connection, tid)?
                .into_iter()
                .filter(|session| str_field(session, "providerInstanceId") != Some(instance))
                .collect()
        } else {
            super::provider_gate::adapter(settings, instance)?;
            // A session that cannot switch models in place restarts for the new one.
            live_sessions(connection, tid)?
                .into_iter()
                .filter(|session| {
                    session["capabilities"]["sessions"]["supportsModelSwitchInSession"]
                        != json!(true)
                })
                .collect()
        };
        if (instance_changed || !selection_sessions.is_empty())
            && runs(connection, tid)?.iter().any(is_active_run)
        {
            return refuse(format!(
                "Thread {tid} has an active turn. Wait for it to finish, then retry the provider selection change."
            ));
        }
    }
    let detaching = match cmd.kind {
        "thread.archive" | "thread.settle" => true,
        // A repaired project folder keeps the thread's path, but its sessions run in the old one.
        "thread.workspace.move" => true,
        _ => workspace_changed || tool_overrides_changed,
    };
    let sessions = if cmd.kind == "thread.runtime-mode.set" {
        // A session that takes a new mode with its next turn stays open.
        live_sessions(connection, tid)?
            .into_iter()
            .filter(|session| {
                session["capabilities"]["sessions"]["supportsRuntimeModeSwitchInSession"]
                    != json!(true)
            })
            .collect()
    } else if detaching {
        live_sessions(connection, tid)?
    } else {
        selection_sessions
    };
    let detaches_live =
        !matches!(cmd.kind, "thread.archive" | "thread.settle") && !sessions.is_empty();
    if detaches_live
        && cmd.kind == "thread.metadata.update"
        && cmd.get("expectedWorktreePath").is_none()
        && cmd.get("continuation").is_none()
        && runs(connection, tid)?
            .iter()
            .any(|run| matches!(run_status(run), "starting" | "running"))
    {
        return refuse(format!(
            "Thread {tid} has an active turn. Stop the current turn to switch worktrees."
        ));
    }
    if detaches_live
        && sessions.iter().any(|session| {
            str_field(session, "id").is_some_and(|id| busy_sessions.iter().any(|b| b == id))
        })
    {
        return refuse(
            "The current session is still running background agents or commands, and this change would end them. Wait for them to finish, or press Stop, then try again.",
        );
    }
    if tool_overrides_changed && unfinished_work(connection, tid)? {
        return refuse("Tools can change once the thread's current work finishes.");
    }
    let mut restored_unsettled_at: Option<Value> = None;
    if cmd.kind == "thread.unsettle"
        && let Some(anchor) = cmd.get("restoreUnsettledAt")
    {
        restored_unsettled_at = Some(match anchor.as_str() {
            None => Value::Null,
            Some(text) => match parse_iso(text) {
                Some(ms) => json!(format_iso(ms)),
                None => {
                    return refuse(format!(
                        "Thread {tid} unsettle anchor {text} is not a valid time."
                    ));
                }
            },
        });
    }
    let mut snoozed_until = Value::Null;
    if cmd.kind == "thread.snooze" {
        let raw = cmd.str("snoozedUntil").unwrap_or_default();
        match parse_iso(raw) {
            Some(ms) if ms > now_ms => snoozed_until = json!(format_iso(ms)),
            _ => {
                return refuse(format!(
                    "Thread {tid} snooze wake time {raw} is not in the future."
                ));
            }
        }
        if let Some(blocker) = snooze_blocker(connection, tid)? {
            return refuse(format!("Thread {tid} {blocker} and cannot be snoozed."));
        }
    }
    let mut mark_unread_visited_at = Value::Null;
    if cmd.kind == "thread.mark-unread" {
        let Some(completed) = latest_run_completed_at(connection, tid)? else {
            return refuse(format!("Thread {tid} has no completed run to mark unread."));
        };
        mark_unread_visited_at = json!(format_iso(parse_iso(&completed).unwrap_or_default() - 1));
    }
    let snoozed = |t: &Value| !is_null(t, "snoozedUntil");
    let mut updated = thread.clone();
    let t = &mut updated;
    let event_type: &'static str = match cmd.kind {
        "thread.archive" => {
            t["archivedAt"] = json!(now);
            t["titleRegeneration"] = Value::Null;
            t["guestShare"] = Value::Null;
            set_or_remove(t, "pullRequests", without_watches(&thread));
            t["updatedAt"] = json!(now);
            "thread.archived"
        }
        "thread.unarchive" => {
            t["archivedAt"] = Value::Null;
            t["updatedAt"] = json!(now);
            "thread.unarchived"
        }
        "thread.settle" => {
            let was_pinned = !is_null(&thread, "pinnedAt");
            let already = str_field(&thread, "settledOverride") == Some("settled")
                && !is_null(&thread, "settledAt")
                && !was_pinned;
            t["settledOverride"] = json!("settled");
            t["settledAt"] = if already {
                thread["settledAt"].clone()
            } else {
                cmd.str("settledAt")
                    .and_then(parse_iso)
                    .map_or_else(|| json!(now), |ms| json!(format_iso(ms)))
            };
            if let Some(recovery) = thread.get("limitRecovery").filter(|r| r.is_object()) {
                let mut recovery = recovery.clone();
                recovery["autoResume"] = json!(false);
                recovery["snooze"] = json!(false);
                t["limitRecovery"] = recovery;
            }
            set_or_remove(t, "pullRequests", without_watches(&thread));
            for key in [
                "unsettledAt",
                "pinnedAt",
                "pinOrderKey",
                "activeOrderKey",
                "activeOrderAt",
                "snoozedUntil",
                "snoozedAt",
            ] {
                t[key] = Value::Null;
            }
            t["updatedAt"] =
                if already && is_null(&thread, "snoozedUntil") && is_null(&thread, "snoozedAt") {
                    thread["updatedAt"].clone()
                } else {
                    json!(now)
                };
            "thread.settled"
        }
        "thread.unsettle" => {
            let already_active = str_field(&thread, "settledOverride") == Some("active");
            t["settledOverride"] = json!("active");
            t["settledAt"] = Value::Null;
            t["unsettledAt"] = if already_active {
                or_null(&thread, "unsettledAt")
            } else {
                restored_unsettled_at.unwrap_or_else(|| json!(now))
            };
            t["updatedAt"] = if already_active {
                thread["updatedAt"].clone()
            } else {
                json!(now)
            };
            "thread.unsettled"
        }
        "thread.snooze" => {
            t["snoozedUntil"] = snoozed_until;
            t["limitRecovery"] = match thread.get("limitRecovery").filter(|r| r.is_object()) {
                Some(recovery) => {
                    let mut recovery = recovery.clone();
                    recovery["snooze"] = json!(false);
                    recovery
                }
                None => Value::Null,
            };
            t["snoozedAt"] = json!(now);
            t["updatedAt"] = json!(now);
            "thread.snoozed"
        }
        "thread.unsnooze" => {
            let awake = !snoozed(&thread);
            t["snoozedUntil"] = Value::Null;
            t["snoozedAt"] = Value::Null;
            t["lastSnoozeWakeAt"] = if awake {
                thread
                    .get("lastSnoozeWakeAt")
                    .cloned()
                    .unwrap_or(Value::Null)
            } else {
                json!(now)
            };
            if awake && thread.get("lastSnoozeWakeAt").is_none() {
                set_or_remove(t, "lastSnoozeWakeAt", None);
            }
            t["updatedAt"] = if awake {
                thread["updatedAt"].clone()
            } else {
                json!(now)
            };
            "thread.unsnoozed"
        }
        "thread.auto-settle.set" => {
            let enabled = cmd.bool("enabled") == Some(true);
            let unchanged = enabled == is_null(&thread, "autoSettleDisabledAt");
            t["autoSettleDisabledAt"] = if enabled {
                Value::Null
            } else if is_null(&thread, "autoSettleDisabledAt") {
                json!(now)
            } else {
                thread["autoSettleDisabledAt"].clone()
            };
            if unchanged {
                t["updatedAt"] = thread["updatedAt"].clone();
            } else {
                t["updatedAt"] = json!(now);
            }
            "thread.auto-settle-set"
        }
        "thread.pin" => {
            let already = !is_null(&thread, "pinnedAt");
            let settled = str_field(&thread, "settledOverride") == Some("settled");
            let promotes = settled || snoozed(&thread);
            if !already {
                t["pinnedAt"] = json!(now);
                if let Some(key) = cmd.get("orderKey") {
                    t["pinOrderKey"] = key.clone();
                }
            }
            if settled {
                t["settledOverride"] = json!("active");
                t["settledAt"] = Value::Null;
                t["unsettledAt"] = json!(now);
            }
            t["snoozedUntil"] = Value::Null;
            t["snoozedAt"] = Value::Null;
            if snoozed(&thread) {
                t["lastSnoozeWakeAt"] = json!(now);
            } else {
                set_or_remove(
                    t,
                    "lastSnoozeWakeAt",
                    thread.get("lastSnoozeWakeAt").cloned(),
                );
                if thread.get("lastSnoozeWakeAt").is_none() {
                    // `{...thread, lastSnoozeWakeAt: undefined}` encodes without the key.
                }
            }
            t["updatedAt"] = if already && !promotes {
                thread["updatedAt"].clone()
            } else {
                json!(now)
            };
            "thread.pinned"
        }
        "thread.unpin" => {
            let already = is_null(&thread, "pinnedAt");
            t["pinnedAt"] = Value::Null;
            t["pinOrderKey"] = Value::Null;
            t["updatedAt"] = if already {
                thread["updatedAt"].clone()
            } else {
                json!(now)
            };
            "thread.unpinned"
        }
        "thread.pin.reorder" => {
            let key = or_null(cmd.value, "orderKey");
            let unchanged = thread.get("pinOrderKey") == Some(&key);
            t["pinOrderKey"] = key;
            t["updatedAt"] = if unchanged {
                thread["updatedAt"].clone()
            } else {
                json!(now)
            };
            "thread.pin-reordered"
        }
        "thread.active.reorder" => {
            t["activeOrderKey"] = or_null(cmd.value, "orderKey");
            t["activeOrderAt"] = json!(now);
            "thread.active-reordered"
        }
        "thread.tool-overrides.set" => {
            t["toolOverrides"] = or_null(cmd.value, "toolOverrides");
            "thread.tool-overrides-updated"
        }
        "thread.group.set" => {
            t["group"] = or_null(cmd.value, "group");
            "thread.tags-updated"
        }
        "thread.tag.set" => {
            let tag = cmd.str("tag").unwrap_or_default().to_owned();
            let mut tags: Vec<Value> = thread
                .get("tags")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            if cmd.bool("tagged") == Some(true) {
                if !tags.iter().any(|t| t == &json!(tag)) {
                    tags.push(json!(tag));
                }
            } else {
                tags.retain(|t| t != &json!(tag));
            }
            t["tags"] = Value::Array(tags);
            "thread.tags-updated"
        }
        "thread.mark-unread" => {
            let expired = date_ms(&thread, "snoozedUntil").is_some_and(|until| until <= now_ms);
            t["lastVisitedAt"] = mark_unread_visited_at;
            if expired {
                t["snoozedUntil"] = Value::Null;
                t["snoozedAt"] = Value::Null;
                t["lastSnoozeWakeAt"] = thread["snoozedUntil"].clone();
            }
            "thread.marked-unread"
        }
        "thread.metadata.update" => {
            if let Some(title) = cmd.get("title") {
                t["title"] = title.clone();
                t["titleRenamed"] = json!(true);
            }
            if let Some(branch) = cmd.get("branch") {
                t["branch"] = branch.clone();
            }
            if let Some(path) = cmd.get("worktreePath") {
                t["worktreePath"] = path.clone();
            }
            match cmd.bool("regenerateTitle") {
                Some(true) => {
                    t["titleRegeneration"] = json!({"requestId": cmd.id, "startedAt": now});
                }
                Some(false) => t["titleRegeneration"] = Value::Null,
                None if cmd.get("title").is_some() => t["titleRegeneration"] = Value::Null,
                None => {}
            }
            t["updatedAt"] = json!(now);
            "thread.metadata-updated"
        }
        "thread.workspace.move" => {
            t["projectId"] = or_null(cmd.value, "projectId");
            t["worktreePath"] = or_null(cmd.value, "worktreePath");
            if workspace_changed {
                t["branch"] = Value::Null;
                t["branchPullRequest"] = Value::Null;
                t["updatedAt"] = json!(now);
            }
            "thread.metadata-updated"
        }
        "thread.title.regeneration.complete" => {
            let request_id = cmd.str("requestId").unwrap_or_default();
            if str_field(&thread["titleRegeneration"], "requestId") == Some(request_id) {
                if let Some(title) = cmd.get("title") {
                    t["title"] = title.clone();
                    t["titleRenamed"] = json!(false);
                }
                if let Some(outcome) = cmd.get("outcome") {
                    let mut last = outcome.clone();
                    last["requestId"] = json!(request_id);
                    last["completedAt"] = json!(now);
                    t["lastTitleRegeneration"] = last;
                }
                t["titleRegeneration"] = Value::Null;
                t["updatedAt"] = json!(now);
            }
            "thread.metadata-updated"
        }
        "thread.pull-request.link" | "thread.pull-request.unlink" => {
            if let Some(next) = pull_request_links(cmd, &thread, now)? {
                *t = next;
            }
            "thread.pull-request-synced"
        }
        "thread.issue.link" | "thread.issue.unlink" => {
            let mut links: Vec<Value> = thread
                .get("issues")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            let key = issue_key(cmd.value);
            let existing = links.iter().position(|link| issue_key(link) == key);
            if cmd.kind == "thread.issue.unlink" {
                if let Some(index) = existing {
                    links.remove(index);
                    t["issues"] = Value::Array(links);
                    t["updatedAt"] = json!(now);
                }
            } else if existing.is_none() {
                links.push(json!({
                    "tracker": cmd.get("tracker"),
                    "host": cmd.str("host").unwrap_or_default().trim().to_lowercase(),
                    "scope": cmd.str("scope").unwrap_or_default().trim(),
                    "key": cmd.str("key").unwrap_or_default().trim(),
                    "projectId": cmd.get("projectId"),
                    "url": cmd.get("url"),
                    "source": cmd.get("source"),
                    "linkedAt": now,
                    "displayKey": cmd.get("displayKey"),
                    "title": cmd.get("title"),
                }));
                t["issues"] = Value::Array(links);
                t["updatedAt"] = json!(now);
            }
            "thread.issue-synced"
        }
        "thread.runtime-mode.set" => {
            t["runtimeMode"] = or_null(cmd.value, "runtimeMode");
            t["updatedAt"] = json!(now);
            "thread.runtime-mode-updated"
        }
        "thread.interaction-mode.set" => {
            t["interactionMode"] = or_null(cmd.value, "interactionMode");
            t["updatedAt"] = json!(now);
            "thread.interaction-mode-updated"
        }
        "thread.model-selection.set" | "provider.switch" => {
            let selection = or_null(cmd.value, "modelSelection");
            let same_instance = thread["providerInstanceId"] == selection["instanceId"];
            t["providerInstanceId"] = or_null(&selection, "instanceId");
            t["modelSelection"] = selection;
            t["updatedAt"] = json!(now);
            if cmd.kind == "thread.model-selection.set" && same_instance {
                "thread.model-selection-updated"
            } else {
                "thread.provider-switched"
            }
        }
        other => return refuse(format!("{other} is not supported by this server yet.")),
    };
    events.push(thread_event(tid, event_type, now, updated.clone()));
    // Archiving ends the guest share, so its waiting files go too.
    effects.extend(super::guest_share::release_effect(
        cmd.id,
        tid,
        &thread["guestShare"],
        &updated["guestShare"],
    ));
    if matches!(
        cmd.kind,
        "thread.metadata.update" | "thread.title.regeneration.complete"
    ) && updated["title"] != thread["title"]
    {
        effects.push(cmd.effect(
            "provider-session.apply-thread-title",
            json!({"type": "provider-session.apply-thread-title", "title": updated["title"]}),
        ));
    }
    if cmd.kind == "thread.metadata.update" && cmd.bool("regenerateTitle") == Some(true) {
        effects.push(cmd.effect(
            "thread-title.generate",
            json!({"type": "thread-title.generate", "kind": {"type": "regenerate"}}),
        ));
    }
    if cmd.kind == "thread.archive" {
        events.extend(archive_cancellations(connection, tid, now)?);
        super::cohort::dispose_all(connection, tid, now, &mut events)?;
    }
    if matches!(cmd.kind, "thread.archive" | "thread.settle") {
        events.extend(super::link_request::close_pending(connection, tid, now)?);
    }
    if !sessions.is_empty() {
        let reason = match cmd.kind {
            "thread.archive" => "Thread archived.",
            "thread.settle" => "Thread settled.",
            "thread.workspace.move" => "Workspace changed.",
            _ if workspace_changed => "Workspace changed.",
            "thread.runtime-mode.set" => "Runtime mode changed.",
            "thread.tool-overrides.set" => "Tools changed.",
            _ => "Provider or model selection changed.",
        };
        let (detached, detach_effects) =
            detach_events(cmd, &sessions, now, reason, cmd.kind == "thread.archive");
        events.extend(detached);
        effects.extend(detach_effects);
    }
    if cmd.kind == "thread.archive" {
        effects.push(cmd.effect("terminal.cleanup", json!({"type": "terminal.cleanup"})));
    }
    Ok(Plan { events, effects })
}

/// `hasRunningDelegatedTasks`.
fn has_running_tasks(connection: &Connection, thread_id: &str) -> Result<bool, Refusal> {
    Ok(super::delegation::subagents(connection, thread_id)?
        .iter()
        .any(|task| {
            task["origin"] == "app_owned"
                && !is_null(task, "childThreadId")
                && matches!(
                    str_field(task, "status"),
                    Some("pending" | "running" | "waiting")
                )
        }))
}

/// `thread.archive` and `thread.unarchive`, with the side chats that follow the thread. One still
/// waiting on delegated tasks stays active, and one archived earlier stays archived.
pub fn decide_archive(
    connection: &Connection,
    cmd: &Cmd<'_>,
    cascade: &[String],
    settings: &Map<String, Value>,
    now: &str,
    busy: &[String],
) -> Result<Plan, Refusal> {
    let archived_at = |id: &str| -> Result<Option<i64>, Refusal> {
        Ok(date_ms(&load_thread(connection, id)?, "archivedAt"))
    };
    let parent_archived_at = archived_at(cmd.thread_id)?;
    let mut plan = decide_thread_mutation_with(connection, cmd, settings, now, busy)?;
    for thread_id in cascade {
        let at = archived_at(thread_id)?;
        let follows = if cmd.kind == "thread.archive" {
            at.is_none() && !has_running_tasks(connection, thread_id)?
        } else {
            at.zip(parent_archived_at)
                .is_some_and(|(at, parent)| at >= parent)
        };
        if !follows {
            continue;
        }
        let command_id = format!("{}:side-chat:{thread_id}", cmd.id);
        let side_chat = Cmd {
            value: cmd.value,
            id: &command_id,
            kind: cmd.kind,
            thread_id,
        };
        let more = decide_thread_mutation_with(connection, &side_chat, settings, now, busy)?;
        plan.events.extend(more.events);
        plan.effects.extend(more.effects);
    }
    Ok(plan)
}

/// `thread.auto-settle`: the sweep's settle, refused when the thread changed since its snapshot.
pub fn decide_auto_settle(
    connection: &Connection,
    cmd: &Cmd<'_>,
    settings: &Map<String, Value>,
    now: &str,
) -> Result<Plan, Refusal> {
    let tid = cmd.thread_id;
    let thread = load_thread(connection, tid)?;
    let snapshot = cmd
        .str("snapshotAt")
        .and_then(parse_iso)
        .unwrap_or_default();
    if !is_null(&thread, "settledOverride")
        || date_ms(&thread, "updatedAt").is_some_and(|at| at > snapshot)
    {
        return refuse(format!("Thread {tid} changed before automatic settlement."));
    }
    if !pending_requests(connection, tid)?.is_empty() {
        return refuse("The thread is waiting for a runtime request.");
    }
    let mut settle = json!({"type": "thread.settle", "commandId": cmd.id, "threadId": tid});
    if let Some(at) = cmd.get("settledAt") {
        settle["settledAt"] = at.clone();
    }
    decide_thread_mutation(connection, &Cmd::new(&settle, tid), settings, now)
}

// ---------------------------------------------------------------------------------------------
// thread.delete

fn attachment_ids(connection: &Connection, thread_id: &str) -> Result<Vec<String>, Refusal> {
    let mut statement = connection
        .prepare(
            "SELECT DISTINCT json_extract(a.value, '$.id')
             FROM orchestration_v2_projection_messages m, json_each(m.payload_json, '$.attachments') a
             WHERE m.thread_id = ?1 AND json_extract(a.value, '$.id') IS NOT NULL",
        )
        .map_err(sql)?;
    let ids = statement
        .query_map([thread_id], |row| row.get::<_, String>(0))
        .map_err(sql)?
        .collect::<rusqlite::Result<Vec<_>>>()
        .map_err(sql)?;
    let mut unique = Vec::new();
    for id in ids {
        if !unique.contains(&id) {
            unique.push(id);
        }
    }
    Ok(unique)
}

/// Live side chats forked from this thread: they go with it.
pub fn live_side_chats(connection: &Connection, thread_id: &str) -> rusqlite::Result<Vec<String>> {
    let mut statement = connection.prepare(
        "SELECT t.thread_id FROM orchestration_v2_projection_context_transfers c
         JOIN orchestration_v2_projection_threads t ON t.thread_id = c.target_thread_id
         WHERE c.source_thread_id = ?1 AND c.type = 'fork' AND t.deleted_at IS NULL
           AND json_extract(t.payload_json, '$.lineage.sideChat') = 1
         ORDER BY c.updated_at",
    )?;
    statement
        .query_map([thread_id], |row| row.get(0))?
        .collect()
}

/// `liveDeletionCascadeIds`: deleting a thread also takes its side chats and the subagents working
/// for it, nested ones too. Parents come before their children.
pub fn live_deletion_cascade(
    connection: &Connection,
    thread_id: &str,
) -> rusqlite::Result<Vec<String>> {
    let nested: Vec<(String, String)> = connection
        .prepare(
            "SELECT t.thread_id, json_extract(t.payload_json, '$.lineage.parentThreadId')
             FROM orchestration_v2_projection_threads t
             WHERE json_extract(t.payload_json, '$.lineage.rootThreadId') = (
                 SELECT json_extract(member.payload_json, '$.lineage.rootThreadId')
                 FROM orchestration_v2_projection_threads member WHERE member.thread_id = ?1)
               AND t.deleted_at IS NULL
               AND json_extract(t.payload_json, '$.lineage.parentThreadId') IS NOT NULL
               AND (json_extract(t.payload_json, '$.lineage.relationshipToParent') = 'subagent'
                 OR json_extract(t.payload_json, '$.lineage.sideChat') = 1)
             ORDER BY t.thread_id",
        )?
        .query_map([thread_id], |row| Ok((row.get(0)?, row.get(1)?)))?
        .collect::<rusqlite::Result<_>>()?;
    let mut queue = vec![thread_id.to_owned()];
    for side_chat in live_side_chats(connection, thread_id)? {
        if !queue.contains(&side_chat) {
            queue.push(side_chat);
        }
    }
    let mut index = 0;
    while index < queue.len() {
        for (child, parent) in &nested {
            if *parent == queue[index] && !queue.contains(child) {
                queue.push(child.clone());
            }
        }
        index += 1;
    }
    queue.remove(0);
    Ok(queue)
}

/// `planThreadDeletion` for one thread.
fn plan_deletion(
    connection: &Connection,
    cmd: &Cmd<'_>,
    now: &str,
) -> Result<(Vec<Event>, Vec<Effect>), Refusal> {
    let tid = cmd.thread_id;
    let thread = load_thread(connection, tid)?;
    let mut deleted = thread.clone();
    if is_null(&thread, "deletedAt") {
        deleted["deletedAt"] = json!(now);
    }
    deleted["titleRegeneration"] = Value::Null;
    deleted["updatedAt"] = json!(now);
    let mut events = vec![thread_event(tid, "thread.deleted", now, deleted)];
    let all_runs = runs(connection, tid)?;
    let active: Vec<&Value> = all_runs
        .iter()
        .filter(|run| {
            matches!(
                run_status(run),
                "preparing" | "queued" | "starting" | "running" | "waiting"
            )
        })
        .collect();
    let active_ids: Vec<&str> = active.iter().filter_map(|r| str_field(r, "id")).collect();
    let cancel = |mut value: Value| {
        value["status"] = json!("cancelled");
        value["completedAt"] = json!(now);
        value
    };
    for run in &active {
        let mut payload = (*run).clone();
        payload["status"] = json!("cancelled");
        payload["queuePosition"] = Value::Null;
        payload["completedAt"] = json!(now);
        events.push(
            Event::new(tid, "run.updated", now, payload)
                .run(str_field(run, "id"))
                .instance(str_field(run, "providerInstanceId")),
        );
    }
    let instance_of = |run_id: &str| {
        active
            .iter()
            .find(|run| str_field(run, "id") == Some(run_id))
            .and_then(|run| str_field(run, "providerInstanceId"))
            .map(str::to_owned)
    };
    for attempt in rows(
        connection,
        "SELECT payload_json FROM orchestration_v2_projection_run_attempts WHERE thread_id = ?1
         ORDER BY run_id, attempt_ordinal",
        tid,
    )? {
        let run_id = str_field(&attempt, "runId").unwrap_or_default().to_owned();
        if active_ids.contains(&run_id.as_str())
            && matches!(str_field(&attempt, "status"), Some("pending" | "running"))
        {
            let node = str_field(&attempt, "rootNodeId").map(str::to_owned);
            events.push(
                Event::new(tid, "run-attempt.updated", now, cancel(attempt))
                    .run(Some(&run_id))
                    .node(node.as_deref())
                    .instance(instance_of(&run_id).as_deref()),
            );
        }
    }
    for node in rows(
        connection,
        "SELECT payload_json FROM orchestration_v2_projection_nodes WHERE thread_id = ?1
         ORDER BY node_id",
        tid,
    )? {
        let run_id = str_field(&node, "runId").unwrap_or_default().to_owned();
        if active_ids.contains(&run_id.as_str())
            && matches!(
                str_field(&node, "status"),
                Some("pending" | "running" | "waiting")
            )
        {
            let node_id = str_field(&node, "id").map(str::to_owned);
            events.push(
                Event::new(tid, "node.updated", now, cancel(node))
                    .run(Some(&run_id))
                    .node(node_id.as_deref())
                    .instance(instance_of(&run_id).as_deref()),
            );
        }
    }
    for request in pending_requests(connection, tid)? {
        let node = str_field(&request, "nodeId").map(str::to_owned);
        let mut payload = request;
        payload["status"] = json!("cancelled");
        payload["responseCapability"] =
            json!({"type": "not_resumable", "reason": "The thread was deleted."});
        payload["resolvedAt"] = json!(now);
        events.push(Event::new(tid, "runtime-request.updated", now, payload).node(node.as_deref()));
    }
    super::cohort::dispose_all(connection, tid, now, &mut events)?;
    let sessions: Vec<Value> = rows(
        connection,
        "SELECT s.payload_json FROM orchestration_v2_projection_provider_sessions s
         JOIN orchestration_v2_projection_provider_session_bindings b
           ON b.provider_session_id = s.provider_session_id
         WHERE b.thread_id = ?1 ORDER BY s.provider_session_id",
        tid,
    )?
    .into_iter()
    .filter(|session| str_field(session, "status") != Some("stopped"))
    .collect();
    let (detached, mut effects) = detach_events(cmd, &sessions, now, "Thread deleted.", true);
    events.extend(detached);
    for kind in [
        "scheduled-tasks.cleanup",
        "terminal.cleanup",
        "preview.cleanup",
    ] {
        effects.push(cmd.effect(kind, json!({"type": kind})));
    }
    let attachments = attachment_ids(connection, tid)?;
    if !attachments.is_empty() {
        effects.push(cmd.effect(
            "attachment.cleanup",
            json!({"type": "attachment.cleanup", "attachmentIds": attachments}),
        ));
    }
    effects.push(cmd.effect(
        "thread-content.purge",
        json!({"type": "thread-content.purge"}),
    ));
    Ok((events, effects))
}

/// The effect types a delete cancels on its threads (`cancelUnsettledEffects`).
pub const DELETE_CANCELS: &[&str] = &[
    "provider-runtime.continue",
    "thread-title.generate",
    "provider-turn.start",
    "provider-turn.restart",
    "provider-thread.rollback",
];

pub fn decide_delete(
    connection: &Connection,
    cmd: &Cmd<'_>,
    cascade: &[String],
    now: &str,
) -> Result<Plan, Refusal> {
    if cmd.bool("onlyIfUnused") == Some(true) {
        let messages: i64 = connection
            .query_row(
                "SELECT COUNT(*) FROM orchestration_v2_projection_messages WHERE thread_id = ?1",
                [cmd.thread_id],
                |row| row.get(0),
            )
            .map_err(sql)?;
        load_thread(connection, cmd.thread_id)?;
        if messages > 0 || !runs(connection, cmd.thread_id)?.is_empty() {
            return Ok(Plan::default());
        }
    }
    let (mut events, mut effects) = plan_deletion(connection, cmd, now)?;
    for thread_id in cascade {
        let command_id = format!("{}:cascade:{thread_id}", cmd.id);
        let cascaded = Cmd {
            value: cmd.value,
            id: &command_id,
            kind: cmd.kind,
            thread_id,
        };
        let (more_events, more_effects) = plan_deletion(connection, &cascaded, now)?;
        events.extend(more_events);
        effects.extend(more_effects);
    }
    let mut threads = vec![cmd.thread_id.to_owned()];
    threads.extend(cascade.iter().cloned());
    cancel_unsettled(connection, &threads, DELETE_CANCELS, "Thread deleted.", now)?;
    Ok(Plan { events, effects })
}

/// `EffectOutbox.cancelUnsettled`, inside the command's transaction.
pub fn cancel_unsettled(
    connection: &Connection,
    thread_ids: &[String],
    effect_types: &[&str],
    reason: &str,
    now: &str,
) -> Result<(), Refusal> {
    for thread_id in thread_ids {
        for effect_type in effect_types {
            connection
                .execute(
                    "UPDATE orchestration_v2_effect_outbox SET status = 'cancelled', lease_owner = NULL,
                       completed_at = ?3, updated_at = ?3, last_error = ?4
                     WHERE thread_id = ?1 AND status IN ('pending', 'running') AND effect_type = ?2",
                    params![thread_id, effect_type, now, reason],
                )
                .map_err(sql)?;
        }
    }
    Ok(())
}

/// Titles default to the first message, so a tombstone cannot keep the real one.
pub const DELETED_THREAD_TITLE: &str = "Deleted thread";

/// Thread tables that hold conversation text (`DELETED_THREAD_CONTENT_TABLES`).
const DELETED_THREAD_CONTENT_TABLES: &[&str] = &[
    "orchestration_v2_turn_item_positions",
    "orchestration_v2_projection_turn_items",
    "orchestration_v2_projection_messages",
    "orchestration_v2_projection_nodes",
    "orchestration_v2_projection_runs",
    "orchestration_v2_projection_subagents",
    "orchestration_v2_projection_context_handoffs",
    "orchestration_v2_projection_runtime_requests",
    "orchestration_v2_projection_plans",
    "mcp_app_model_context",
    "projection_thread_messages",
];

/// The `thread-content.purge` effect (`ProjectionMaintenance.purgeDeletedThread`): a deleted
/// thread nothing live still shows keeps only its tombstone row, its created/deleted events and
/// the metadata storage cleanup reads.
pub fn purge_deleted_thread(
    connection: &Connection,
    thread_id: &str,
    now: &str,
) -> rusqlite::Result<()> {
    let purgeable: bool = connection.query_row(
        "WITH RECURSIVE shown(thread_id) AS (
           SELECT thread_id FROM orchestration_v2_projection_threads WHERE deleted_at IS NULL
           UNION
           SELECT transfer.source_thread_id
           FROM orchestration_v2_projection_context_transfers AS transfer
           JOIN orchestration_v2_projection_threads AS target
             ON target.thread_id = transfer.target_thread_id
           WHERE transfer.type = 'merge_back' AND transfer.status = 'pending'
             AND target.deleted_at IS NULL
           UNION
           SELECT json_extract(fork.payload_json, '$.forkedFrom.threadId')
           FROM shown
           JOIN orchestration_v2_projection_threads AS fork ON fork.thread_id = shown.thread_id
           WHERE json_extract(fork.payload_json, '$.forkedFrom.type') = 'run'
         )
         SELECT EXISTS (
           SELECT 1 FROM orchestration_v2_projection_threads AS thread
           WHERE thread.thread_id = ?1 AND thread.deleted_at IS NOT NULL
             AND thread.thread_id NOT IN (SELECT thread_id FROM shown WHERE thread_id IS NOT NULL)
             AND NOT EXISTS (
               SELECT 1 FROM orchestration_v2_effect_outbox AS effect
               WHERE effect.thread_id = thread.thread_id
                 AND effect.status IN ('pending', 'running')
                 AND effect.effect_type NOT IN ('thread-content.purge', 'thread-title.generate'))
             AND NOT EXISTS (
               SELECT 1 FROM orchestration_v2_projection_subagents AS task
               JOIN orchestration_v2_projection_threads AS parent
                 ON parent.thread_id = task.thread_id
               WHERE task.child_thread_id = thread.thread_id
                 AND task.status IN ('idle', 'pending', 'running', 'waiting')
                 AND parent.deleted_at IS NULL))",
        [thread_id],
        |row| row.get(0),
    )?;
    if !purgeable {
        return Ok(());
    }
    let tombstone = "(SELECT json_remove(json_set(payload_json, '$.title', ?2), '$.guestShare')
                      FROM orchestration_v2_projection_threads WHERE thread_id = ?1)";
    connection.execute(
        "UPDATE orchestration_events
         SET payload_json = json_remove(json_set(payload_json, '$.title', ?2), '$.guestShare')
         WHERE application_event_version = 2 AND aggregate_kind = 'thread' AND stream_id = ?1
           AND event_type IN ('thread.created', 'thread.deleted')",
        params![thread_id, DELETED_THREAD_TITLE],
    )?;
    connection.execute(
        &format!(
            "UPDATE orchestration_events
             SET event_type = 'thread.deleted', payload_json = {tombstone}, metadata_json = '{{}}'
             WHERE sequence = (SELECT MAX(sequence) FROM orchestration_events
                               WHERE application_event_version = 2 AND aggregate_kind = 'thread'
                                 AND stream_id = ?1)
               AND event_type NOT IN ('thread.created', 'thread.deleted')
               AND NOT (event_type = 'run.updated'
                        AND json_extract(payload_json, '$.status') = 'running')"
        ),
        params![thread_id, DELETED_THREAD_TITLE],
    )?;
    for table in DELETED_THREAD_CONTENT_TABLES {
        connection.execute(
            &format!("DELETE FROM {table} WHERE thread_id = ?1"),
            [thread_id],
        )?;
    }
    connection.execute(
        "DELETE FROM orchestration_events
         WHERE application_event_version = 2 AND aggregate_kind = 'thread' AND stream_id = ?1
           AND event_type NOT IN ('thread.created', 'thread.deleted')
           AND NOT (event_type = 'run.updated'
                    AND json_extract(payload_json, '$.status') = 'running')
           AND sequence < (SELECT MAX(sequence) FROM orchestration_events
                           WHERE application_event_version = 2 AND aggregate_kind = 'thread'
                             AND stream_id = ?1)",
        [thread_id],
    )?;
    connection.execute(
        "DELETE FROM orchestration_v2_effect_outbox
         WHERE thread_id = ?1 AND status IN ('succeeded', 'cancelled')",
        [thread_id],
    )?;
    connection.execute(
        "UPDATE orchestration_v2_effect_outbox
         SET payload_json = CASE
               WHEN json_type(payload_json, '$.title') = 'text'
                 THEN json_set(payload_json, '$.title', ?2)
               ELSE json_remove(payload_json, '$.feedback', '$.answers') END,
             last_error = NULL
         WHERE thread_id = ?1 AND status = 'failed'",
        params![thread_id, DELETED_THREAD_TITLE],
    )?;
    connection.execute(
        "UPDATE orchestration_v2_legacy_imports SET transcript_imported_at = ?2
         WHERE thread_id = ?1 AND transcript_imported_at IS NULL",
        params![thread_id, now],
    )?;
    connection.execute(
        "UPDATE projection_threads SET title = ?2 WHERE thread_id = ?1",
        params![thread_id, DELETED_THREAD_TITLE],
    )?;
    connection.execute(
        &format!(
            "UPDATE orchestration_v2_projection_threads SET title = ?2, payload_json = {tombstone}
             WHERE thread_id = ?1 AND deleted_at IS NOT NULL"
        ),
        params![thread_id, DELETED_THREAD_TITLE],
    )?;
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// thread.fork

/// `runForSourcePoint`.
fn fork_source_run(
    connection: &Connection,
    source_id: &str,
    point: &Value,
) -> Result<Option<Value>, Refusal> {
    let all = runs(connection, source_id)?;
    Ok(match str_field(point, "type") {
        Some("latest_stable") => all
            .into_iter()
            .filter(|run| run_status(run) == "completed" && !is_null(run, "checkpointId"))
            .max_by_key(|run| run["ordinal"].as_i64()),
        Some("run") => {
            let id = str_field(point, "runId");
            all.into_iter().find(|run| str_field(run, "id") == id)
        }
        Some("checkpoint") => {
            let checkpoint = read_payload(
                connection,
                "orchestration_v2_projection_checkpoints",
                "checkpoint_id",
                str_field(point, "checkpointId").unwrap_or_default(),
            )
            .map_err(sql)?;
            let run_id = checkpoint
                .as_ref()
                .and_then(|c| str_field(c, "runId"))
                .map(str::to_owned);
            all.into_iter()
                .find(|run| run_id.is_some() && str_field(run, "id") == run_id.as_deref())
        }
        _ => None,
    })
}

/// `dispatchThreadFork` + `ThreadForkService.plan`.
#[allow(clippy::too_many_lines)]
pub fn decide_fork(
    connection: &Connection,
    cmd: &Cmd<'_>,
    settings: &Map<String, Value>,
    now: &str,
) -> Result<Plan, Refusal> {
    let source_id = cmd.str("sourceThreadId").unwrap_or_default();
    let target_id = cmd.thread_id;
    let source = load_thread(connection, source_id).map_err(|_| {
        Refusal(format!(
            "Failed to load orchestration projection for thread {source_id}."
        ))
    })?;
    if !is_null(&source, "deletedAt") {
        return refuse(format!("Thread {source_id} was deleted."));
    }
    let side_chat = cmd.bool("sideChat") == Some(true);
    if read_payload(
        connection,
        "orchestration_v2_projection_threads",
        "thread_id",
        target_id,
    )
    .map_err(sql)?
    .is_some()
    {
        return refuse(format!(
            "Thread {target_id} already exists. Use a new thread id."
        ));
    }
    let point = cmd.get("sourcePoint").cloned().unwrap_or(Value::Null);
    let run = fork_source_run(connection, source_id, &point)?;
    if run.is_none() && !(side_chat && str_field(&point, "type") == Some("latest_stable")) {
        return refuse(format!(
            "No stable source run was found for fork source {}.",
            str_field(&point, "type").unwrap_or_default()
        ));
    }
    if let Some(run) = &run
        && !matches!(
            run_status(run),
            "completed" | "waiting" | "failed" | "interrupted" | "cancelled"
        )
    {
        return refuse(format!(
            "Fork source run {} is {}; in-progress and rolled-back runs cannot be forked.",
            str_field(run, "id").unwrap_or_default(),
            run_status(run)
        ));
    }
    let lineage = &source["lineage"];
    if side_chat && lineage.get("sideChat") == Some(&json!(true)) {
        return refuse("A side chat cannot start another side chat.");
    }
    if side_chat
        && (str_field(lineage, "relationshipToParent") == Some("subagent")
            || !is_null(&source, "delegatedFrom"))
    {
        return refuse("A subagent cannot start a side chat.");
    }
    // A fork the user sees as its own thread stays with its source's group, and an ungrouped
    // source joins a new one with it. A side chat does not.
    let groups = !side_chat && settings.get("threadGroupsEnabled") == Some(&json!(true));
    let made_group = if groups && is_null(&source, "group") {
        super::groups::new_group_for(&source)
    } else {
        None
    };
    let group = match (groups, is_null(&source, "group")) {
        (false, _) => None,
        (true, true) => made_group.clone(),
        (true, false) => Some(source["group"].clone()),
    };
    let mut target = source.clone();
    if let Value::Object(object) = &mut target {
        for key in ["delegatedFrom", "workflowRun", "handoff", "group"] {
            object.remove(key);
        }
    }
    if let Some(group) = &group {
        target["group"] = group.clone();
    }
    set_or_remove(&mut target, "pullRequests", without_watches(&source));
    let created_by = cmd.str("createdBy").unwrap_or("user");
    let creation_source = cmd.str("creationSource").unwrap_or("web");
    target["createdBy"] = json!(created_by);
    target["creationSource"] = json!(creation_source);
    target["id"] = json!(target_id);
    target["title"] = cmd.get("title").cloned().unwrap_or_else(|| {
        json!(format!(
            "{} fork",
            str_field(&source, "title").unwrap_or_default()
        ))
    });
    target["titleRegeneration"] = Value::Null;
    target["titleRenamed"] = json!(false);
    target["activeProviderThreadId"] = Value::Null;
    let mut new_lineage = json!({
        "parentThreadId": source_id,
        "relationshipToParent": "fork",
        "rootThreadId": lineage.get("rootThreadId").cloned().unwrap_or(Value::Null),
    });
    if side_chat {
        new_lineage["sideChat"] = json!(true);
    }
    target["lineage"] = new_lineage;
    target["forkedFrom"] = match &run {
        Some(run) => json!({"type": "run", "threadId": source_id, "runId": run["id"]}),
        None => Value::Null,
    };
    let created_at = cmd
        .str("createdAt")
        .and_then(parse_iso)
        .map_or_else(|| now.to_owned(), format_iso);
    target["createdAt"] = json!(created_at);
    target["updatedAt"] = json!(created_at);
    for key in [
        "archivedAt",
        "settledOverride",
        "settledAt",
        "snoozedUntil",
        "snoozedAt",
        "lastSnoozeWakeAt",
        "pinnedAt",
        "pinOrderKey",
        "activeOrderKey",
        "activeOrderAt",
        "autoSettleDisabledAt",
        "guestShare",
        "lastVisitedAt",
        "opens",
        "deletedAt",
    ] {
        target[key] = Value::Null;
    }
    let source_instance = str_field(&source, "providerInstanceId").map(str::to_owned);
    let run_instance = run
        .as_ref()
        .and_then(|run| str_field(run, "providerInstanceId"))
        .map(str::to_owned)
        .or_else(|| source_instance.clone());
    let mut source_point = json!({"threadId": source_id});
    let mut strong = false;
    let mut token_usage = None;
    if let Some(run) = &run {
        source_point["runId"] = run["id"].clone();
        if let Some(checkpoint) = run.get("checkpointId").filter(|c| !c.is_null()) {
            source_point["checkpointId"] = checkpoint.clone();
        }
        let provider_thread = read_payload(
            connection,
            "orchestration_v2_projection_provider_threads",
            "provider_thread_id",
            str_field(run, "providerThreadId").unwrap_or_default(),
        )
        .map_err(sql)?;
        if let Some(reference) = provider_thread
            .as_ref()
            .and_then(|t| t.get("nativeThreadRef"))
            .filter(|r| !r.is_null())
        {
            source_point["providerThreadRef"] = reference.clone();
            strong = str_field(reference, "strength") == Some("strong");
        }
        let turn: Option<Value> = connection
            .query_row(
                "SELECT payload_json FROM orchestration_v2_projection_provider_turns
                 WHERE run_attempt_id = ?1 ORDER BY ordinal DESC LIMIT 1",
                [str_field(run, "activeAttemptId").unwrap_or_default()],
                |row| row.get::<_, String>(0),
            )
            .optional()
            .map_err(sql)?
            .map(|text| parse_payload(&text))
            .transpose()
            .map_err(sql)?;
        if let Some(turn) = &turn {
            if let Some(reference) = turn.get("nativeTurnRef").filter(|r| !r.is_null()) {
                source_point["providerTurnRef"] = reference.clone();
            }
            if strong && matches!(run_status(run), "completed" | "waiting") {
                token_usage = turn.get("tokenUsage").cloned();
            }
        }
    }
    let transfer_id = format!(
        "context-transfer:type:fork:source-thread:{}:target-thread:{}:{}",
        ids::enc(source_id),
        ids::enc(target_id),
        ids::uuid()
    );
    let mut transfer = json!({
        "id": transfer_id,
        "type": "fork",
        "sourceThreadId": source_id,
        "targetThreadId": target_id,
        "sourcePoint": source_point,
        "basePoint": null,
        "sourceProviderInstanceId": run_instance,
    });
    if let Some(usage) = token_usage {
        transfer["sourceTokenUsage"] = usage;
    }
    for (key, value) in [
        ("targetProviderInstanceId", Value::Null),
        ("targetRunId", Value::Null),
        ("status", json!("pending")),
        ("resolution", Value::Null),
        ("createdBy", json!(created_by)),
        (
            "error",
            if strong {
                Value::Null
            } else {
                json!("Source provider thread does not expose a strong native thread ref.")
            },
        ),
        ("createdAt", json!(created_at)),
        ("updatedAt", json!(created_at)),
        ("consumedAt", Value::Null),
    ] {
        transfer[key] = value;
    }
    let target_instance = str_field(&target, "providerInstanceId").map(str::to_owned);
    let transfer_instance = str_field(&transfer, "sourceProviderInstanceId")
        .map(str::to_owned)
        .or(target_instance);
    let mut events = vec![thread_event(
        target_id,
        "thread.created",
        &created_at,
        target,
    )];
    if let Some(group) = made_group {
        let mut grouped = source.clone();
        grouped["group"] = group;
        events.push(thread_event(
            source_id,
            "thread.tags-updated",
            &created_at,
            grouped,
        ));
    }
    events.push(
        Event::new(target_id, "context-transfer.created", &created_at, transfer)
            .instance(transfer_instance.as_deref()),
    );
    Ok(Plan {
        events,
        effects: Vec::new(),
    })
}

/// `contextSourcePointForRun`, with the run's provider thread.
fn context_source_point(
    connection: &Connection,
    thread_id: &str,
    run: &Value,
) -> Result<(Value, Option<Value>), Refusal> {
    let mut point = json!({"threadId": thread_id, "runId": run["id"]});
    if let Some(checkpoint) = run.get("checkpointId").filter(|c| !c.is_null()) {
        point["checkpointId"] = checkpoint.clone();
    }
    let provider_thread = match str_field(run, "providerThreadId") {
        Some(id) => read_payload(
            connection,
            "orchestration_v2_projection_provider_threads",
            "provider_thread_id",
            id,
        )
        .map_err(sql)?,
        None => None,
    };
    if let Some(reference) = provider_thread
        .as_ref()
        .and_then(|t| t.get("nativeThreadRef"))
        .filter(|r| !r.is_null())
    {
        point["providerThreadRef"] = reference.clone();
    }
    let turn: Option<Value> = connection
        .query_row(
            "SELECT payload_json FROM orchestration_v2_projection_provider_turns
             WHERE run_attempt_id = ?1 ORDER BY ordinal DESC LIMIT 1",
            [str_field(run, "activeAttemptId").unwrap_or_default()],
            |row| row.get::<_, String>(0),
        )
        .optional()
        .map_err(sql)?
        .map(|text| parse_payload(&text))
        .transpose()
        .map_err(sql)?;
    if let Some(reference) = turn
        .as_ref()
        .and_then(|t| t.get("nativeTurnRef"))
        .filter(|r| !r.is_null())
    {
        point["providerTurnRef"] = reference.clone();
    }
    Ok((point, provider_thread))
}

fn context_transfers(connection: &Connection, thread_id: &str) -> Result<Vec<Value>, Refusal> {
    rows(
        connection,
        "SELECT payload_json FROM orchestration_v2_projection_context_transfers
         WHERE (source_thread_id = ?1 OR target_thread_id = ?1) ORDER BY rowid ASC",
        thread_id,
    )
}

// ---------------------------------------------------------------------------------------------
// thread.merge_back

/// `dispatchThreadMergeBack`: a pending merge-back transfer from a fork into the thread it
/// forked from, superseding the pair's earlier pending one.
pub fn decide_merge_back(
    connection: &Connection,
    cmd: &Cmd<'_>,
    now: &str,
) -> Result<Plan, Refusal> {
    let source_id = cmd.str("sourceThreadId").unwrap_or_default();
    let target_id = cmd.str("targetThreadId").unwrap_or_default();
    let source = load_thread(connection, source_id)?;
    let target = load_thread(connection, target_id)?;
    let lineage = &source["lineage"];
    if str_field(lineage, "relationshipToParent") != Some("fork")
        || str_field(lineage, "parentThreadId") != Some(target_id)
    {
        return refuse(format!("Thread {source_id} is not a fork of {target_id}."));
    }
    if !is_null(&source, "deletedAt") {
        return refuse(format!("Thread {source_id} was deleted."));
    }
    if !is_null(&target, "deletedAt") || !is_null(&target, "archivedAt") {
        return refuse(format!("Thread {target_id} is archived or deleted."));
    }
    if runs(connection, target_id)?
        .iter()
        .any(|run| is_active_run(run) || run_status(run) == "queued")
    {
        return refuse(
            "Finish or stop the target thread's active work and clear its queue before merging back.",
        );
    }
    let target_transfers = context_transfers(connection, target_id)?;
    let pending_merge = |transfer: &&Value| {
        str_field(transfer, "type") == Some("merge_back")
            && str_field(transfer, "status") == Some("pending")
            && str_field(transfer, "targetThreadId") == Some(target_id)
    };
    if target_transfers
        .iter()
        .filter(pending_merge)
        .any(|transfer| str_field(transfer, "sourceThreadId") != Some(source_id))
    {
        return refuse(format!(
            "Thread {target_id} already has pending context from another side chat or fork. Send a message there first."
        ));
    }
    let point = cmd.get("sourcePoint").cloned().unwrap_or(Value::Null);
    let Some(run) = fork_source_run(connection, source_id, &point)? else {
        return refuse(format!(
            "No stable source run was found for merge-back source {}.",
            str_field(&point, "type").unwrap_or_default()
        ));
    };
    if !matches!(run_status(&run), "completed" | "waiting") {
        return refuse(format!(
            "Merge-back source run {} is {}; only provider-finished runs are supported.",
            str_field(&run, "id").unwrap_or_default(),
            run_status(&run)
        ));
    }
    let Some(fork) = context_transfers(connection, source_id)?
        .into_iter()
        .rev()
        .find(|transfer| {
            str_field(transfer, "type") == Some("fork")
                && str_field(transfer, "sourceThreadId") == Some(target_id)
                && str_field(transfer, "targetThreadId") == Some(source_id)
        })
    else {
        return refuse(format!(
            "No fork transfer exists between {target_id} and {source_id}."
        ));
    };
    let (source_point, provider_thread) = context_source_point(connection, source_id, &run)?;
    let created_at = cmd
        .str("createdAt")
        .and_then(parse_iso)
        .map_or_else(|| now.to_owned(), format_iso);
    let transfer_id = format!(
        "context-transfer:type:merge_back:source-thread:{}:target-thread:{}:{}",
        ids::enc(source_id),
        ids::enc(target_id),
        ids::uuid()
    );
    let instance = str_field(&run, "providerInstanceId").map(str::to_owned);
    let mut events = Vec::new();
    for pending in target_transfers.iter().filter(pending_merge) {
        if str_field(pending, "sourceThreadId") != Some(source_id) {
            continue;
        }
        let mut superseded = pending.clone();
        superseded["status"] = json!("superseded");
        superseded["error"] = json!(format!("Superseded by merge-back transfer {transfer_id}."));
        superseded["updatedAt"] = json!(created_at);
        events.push(
            Event::new(
                target_id,
                "context-transfer.updated",
                &created_at,
                superseded,
            )
            .instance(instance.as_deref()),
        );
    }
    let transfer = json!({
        "id": transfer_id,
        "type": "merge_back",
        "sourceThreadId": source_id,
        "targetThreadId": target_id,
        "sourcePoint": source_point,
        "basePoint": fork["sourcePoint"],
        "sourceProviderInstanceId": run["providerInstanceId"],
        "targetProviderInstanceId": target["modelSelection"]["instanceId"],
        "targetRunId": null,
        "status": "pending",
        "resolution": null,
        "createdBy": cmd.str("createdBy").unwrap_or("user"),
        "error": if provider_thread.is_none() {
            json!("Source merge-back run has no provider thread.")
        } else {
            Value::Null
        },
        "createdAt": created_at,
        "updatedAt": created_at,
        "consumedAt": null,
    });
    events.push(
        Event::new(target_id, "context-transfer.created", &created_at, transfer)
            .instance(instance.as_deref()),
    );
    Ok(Plan {
        events,
        effects: Vec::new(),
    })
}

// ---------------------------------------------------------------------------------------------
// checkpoint.rollback

/// `dispatchCheckpointRollback`: the refusals and the request; the provider-side rewind runs on
/// the `provider-thread.rollback` effect.
#[allow(clippy::too_many_lines)]
pub fn decide_rollback(connection: &Connection, cmd: &Cmd<'_>, now: &str) -> Result<Plan, Refusal> {
    let tid = cmd.thread_id;
    let thread = load_thread(connection, tid)?;
    if !is_null(&thread, "deletedAt") {
        return refuse(format!("Thread {tid} is deleted."));
    }
    if !is_null(&thread, "archivedAt") {
        return refuse(format!("Thread {tid} is archived."));
    }
    let provider_thread = str_field(&thread, "activeProviderThreadId")
        .map(|id| {
            read_payload(
                connection,
                "orchestration_v2_projection_provider_threads",
                "provider_thread_id",
                id,
            )
            .map_err(sql)
        })
        .transpose()?
        .flatten()
        .ok_or_else(|| Refusal("No active provider thread exists for rollback.".into()))?;
    let provider_thread_id = str_field(&provider_thread, "id")
        .unwrap_or_default()
        .to_owned();
    if is_null(&provider_thread, "providerSessionId") {
        return refuse(format!(
            "Provider thread {provider_thread_id} has no provider session."
        ));
    }
    let checkpoint_id = cmd.str("checkpointId").unwrap_or_default();
    let scope_id = cmd.str("scopeId").unwrap_or_default();
    let checkpoint = read_payload(
        connection,
        "orchestration_v2_projection_checkpoints",
        "checkpoint_id",
        checkpoint_id,
    )
    .map_err(sql)?
    .filter(|c| str_field(c, "threadId").is_none_or(|t| t == tid))
    .ok_or_else(|| Refusal(format!("Checkpoint {checkpoint_id} was not found.")))?;
    let restore_files = cmd.bool("restoreFiles");
    let app_ordinal = checkpoint["appRunOrdinal"].as_i64();
    let within = checkpoint["ordinalWithinScope"]
        .as_i64()
        .unwrap_or_default();
    let baseline = app_ordinal.is_none() && is_null(&checkpoint, "runId");
    if baseline && within > 0 {
        if restore_files != Some(false) {
            return refuse(
                "The preceding run has no file checkpoint. Rewind the conversation and keep file changes.",
            );
        }
        let rewind_handoff = read_payload(
            connection,
            "orchestration_v2_projection_checkpoint_scopes",
            "scope_id",
            cmd.str("scopeId").unwrap_or_default(),
        )
        .map_err(sql)?
        .filter(|scope| {
            str_field(scope, "threadId") == Some(tid)
                && str_field(&checkpoint, "scopeId") == str_field(scope, "id")
                && str_field(&checkpoint, "status") != Some("stale")
                && str_field(&provider_thread, "providerInstanceId")
                    == str_field(&thread["modelSelection"], "instanceId")
        })
        .map(|scope| {
            super::rollback::rewind_handoff(connection, tid, &provider_thread, &checkpoint, &scope)
        })
        .transpose()
        .map_err(sql)?
        .flatten();
        if rewind_handoff.is_none_or(|handoff| handoff["delivery"]["status"] != "inline") {
            return refuse(
                "The provider conversation cannot be restored to the start of this handoff.",
            );
        }
    }
    let status = str_field(&checkpoint, "status").unwrap_or_default();
    let restorable = status == "ready"
        || (status == "error" && restore_files == Some(false))
        || (status == "missing" && restore_files == Some(false));
    if !restorable {
        return refuse(format!(
            "Checkpoint {checkpoint_id} is {status} and cannot be restored."
        ));
    }
    let scope = read_payload(
        connection,
        "orchestration_v2_projection_checkpoint_scopes",
        "scope_id",
        scope_id,
    )
    .map_err(sql)?
    .ok_or_else(|| Refusal(format!("Checkpoint scope {scope_id} was not found.")))?;
    let actual = str_field(&checkpoint, "scopeId").unwrap_or_default();
    if actual != scope_id {
        return refuse(format!(
            "Checkpoint {checkpoint_id} belongs to scope {actual}, not {scope_id}."
        ));
    }
    if str_field(&scope, "kind") == Some("repository") {
        return refuse(format!(
            "Checkpoint {checkpoint_id} belongs to a tracked repository; roll back to the thread's own checkpoint instead."
        ));
    }
    if restore_files != Some(false)
        && !super::rollback::is_restore_isolated(
            connection,
            &thread,
            str_field(&scope, "cwd").unwrap_or_default(),
        )
        .map_err(sql)?
    {
        return refuse(
            "File restore requires an isolated worktree. This workspace may contain changes from another thread or a side chat. Rewind the conversation without restoring files instead, or delete side chats you no longer need.",
        );
    }
    let target = app_ordinal.unwrap_or(within);
    if !baseline && target > 0 {
        let run = runs(connection, tid)?
            .into_iter()
            .find(|run| run["ordinal"].as_i64() == Some(target));
        let turn: Option<Value> = match &run {
            Some(run) if run_status(run) != "rolled_back" => connection
                .query_row(
                    "SELECT payload_json FROM orchestration_v2_projection_provider_turns
                     WHERE run_attempt_id = ?1 ORDER BY ordinal DESC LIMIT 1",
                    [str_field(run, "activeAttemptId").unwrap_or_default()],
                    |row| row.get::<_, String>(0),
                )
                .optional()
                .map_err(sql)?
                .map(|text| parse_payload(&text))
                .transpose()
                .map_err(sql)?,
            _ => None,
        };
        let Some(turn) = turn else {
            return refuse(format!(
                "Cannot roll back to checkpoint {checkpoint_id}: its provider turn is unavailable."
            ));
        };
        let owner = str_field(&turn, "providerThreadId").unwrap_or_default();
        if owner != provider_thread_id {
            return refuse(format!(
                "Cannot roll back provider thread {provider_thread_id} to checkpoint {checkpoint_id}: target provider turn {} belongs to provider thread {owner}.",
                str_field(&turn, "id").unwrap_or_default()
            ));
        }
    }
    let mut updated = thread.clone();
    updated["rollbackRequestId"] = json!(cmd.id);
    updated["rollbackFailure"] = Value::Null;
    updated["rollbackUnrestored"] = Value::Null;
    updated["updatedAt"] = json!(now);
    let mut request = json!({"type": "provider-thread.rollback"});
    if let Some(restore) = restore_files {
        request["restoreFiles"] = json!(restore);
    }
    request["providerThreadId"] = json!(provider_thread_id);
    request["checkpointId"] = json!(checkpoint_id);
    request["scopeId"] = json!(scope_id);
    Ok(Plan {
        events: vec![
            thread_event(tid, "thread.metadata-updated", now, updated),
            Event::new(
                tid,
                "checkpoint.rollback-requested",
                now,
                json!({"scopeId": scope_id, "checkpointId": checkpoint_id, "requestedAt": now}),
            )
            .instance(str_field(&thread["modelSelection"], "instanceId")),
        ],
        effects: vec![cmd.effect(
            &format!("provider-thread.rollback:{provider_thread_id}:{checkpoint_id}"),
            request,
        )],
    })
}

/// `ROLLBACK_FAILED_MESSAGE`.
pub const ROLLBACK_FAILED: &str = "The provider could not roll back this conversation. Try again; if it keeps failing, check the provider and server logs.";

/// `checkpoint.rollback.fail` (`dispatchCheckpointRollbackFail`): the thread shows the failure.
pub fn decide_rollback_fail(
    connection: &Connection,
    thread_id: &str,
    request_id: &str,
    message: &str,
    now: &str,
) -> Result<Plan, Refusal> {
    let thread = load_thread(connection, thread_id)?;
    if !is_null(&thread, "deletedAt") {
        return refuse(NO_EVENTS);
    }
    if str_field(&thread, "rollbackRequestId") != Some(request_id) {
        return refuse(format!(
            "Rollback {request_id} is no longer the thread's current rollback."
        ));
    }
    let mut updated = thread;
    updated["rollbackFailure"] = json!({"requestId": request_id, "message": message});
    updated["updatedAt"] = json!(now);
    Ok(Plan {
        events: vec![thread_event(
            thread_id,
            "thread.metadata-updated",
            now,
            updated,
        )],
        effects: Vec::new(),
    })
}

// ---------------------------------------------------------------------------------------------
// Queued runs

/// A queued message settling cancels instead of waiting for: the user did not write it.
fn sent_automatically(message: &Value) -> bool {
    message["role"] == "user"
        && (message["createdBy"] != "user"
            || ["scheduledTaskId", "notification", "delegatedCompletion"]
                .iter()
                .any(|key| message.get(key).is_some_and(|value| !value.is_null())))
}

/// `queueLane`: 0 delegated completion, 1 notification, 2 user message.
fn queue_lane(message: Option<&Value>) -> usize {
    let present = |key| {
        message
            .and_then(|m| m.get(key))
            .is_some_and(|v| !v.is_null())
    };
    if present("delegatedCompletion") {
        0
    } else if present("notification") {
        1
    } else {
        2
    }
}

/// `queuedRunsInDeliveryOrder`, each run paired with `isAutomaticCompletionRun`: every lane keeps
/// its queue order and the lanes interleave by request time.
pub fn queued_in_delivery_order(
    connection: &Connection,
    thread_id: &str,
) -> Result<Vec<(Value, bool)>, Refusal> {
    let mut queued: Vec<Value> = runs(connection, thread_id)?
        .into_iter()
        .filter(|run| run_status(run) == "queued")
        .collect();
    let ordinal = |run: &Value| run["ordinal"].as_i64().unwrap_or_default();
    queued.sort_by_key(|run| {
        (
            run["queuePosition"]
                .as_i64()
                .unwrap_or_else(|| ordinal(run)),
            ordinal(run),
        )
    });
    let mut lanes: [Vec<Value>; 3] = Default::default();
    for run in queued {
        let message = read_payload(
            connection,
            "orchestration_v2_projection_messages",
            "message_id",
            str_field(&run, "userMessageId").unwrap_or_default(),
        )
        .map_err(sql)?;
        lanes[queue_lane(message.as_ref())].push(run);
    }
    let requested = |run: &Value| {
        str_field(run, "requestedAt")
            .and_then(parse_iso)
            .unwrap_or_default()
    };
    let mut indexes = [0usize; 3];
    let mut ordered = Vec::new();
    loop {
        let mut next: Option<usize> = None;
        for lane in 0..3 {
            if let Some(run) = lanes[lane].get(indexes[lane])
                && next.is_none_or(|n| requested(run) < requested(&lanes[n][indexes[n]]))
            {
                next = Some(lane);
            }
        }
        let Some(lane) = next else {
            return Ok(ordered);
        };
        ordered.push((lanes[lane][indexes[lane]].clone(), lane != 2));
        indexes[lane] += 1;
    }
}

/// `holdStoppedThread` for Stop: queued runs wait for the user, pull request watches end, and no
/// delegated result wakes the thread.
/// (Usage-limit recovery and buffered provider notifications have no source on this server.)
pub fn hold_stopped_thread(
    connection: &Connection,
    thread_id: &str,
    completion_run_id: Option<&str>,
    now: &str,
    events: &mut Vec<Event>,
) -> Result<(), Refusal> {
    for run in runs(connection, thread_id)? {
        if run_status(&run) != "queued" || run.get("queueHeld") == Some(&json!(true)) {
            continue;
        }
        let mut held = run.clone();
        held["queueHeld"] = json!(true);
        events.push(
            Event::new(thread_id, "run.updated", now, held)
                .run(str_field(&run, "id"))
                .instance(str_field(&run, "providerInstanceId")),
        );
    }
    let mut thread = load_thread(connection, thread_id)?;
    let watched = thread
        .get("pullRequests")
        .and_then(Value::as_array)
        .is_some_and(|links| links.iter().any(|link| link.get("watch").is_some()));
    if watched && let Some(links) = without_watches(&thread) {
        thread["pullRequests"] = links;
        events.push(thread_event(
            thread_id,
            "thread.pull-request-synced",
            now,
            thread,
        ));
    }
    super::cohort::dispose_stopped(connection, thread_id, completion_run_id, now, events)?;
    events.extend(super::link_request::close_pending(
        connection, thread_id, now,
    )?);
    Ok(())
}

/// Stop ends delegated tasks only when the thread owns some (`stopDelegatedTasks`).
pub fn owns_delegated_tasks(connection: &Connection, thread_id: &str) -> Result<bool, Refusal> {
    connection
        .query_row(
            "SELECT EXISTS (SELECT 1 FROM orchestration_v2_projection_subagents
             WHERE thread_id = ?1 AND origin = 'app_owned'
               AND (child_thread_id IS NOT NULL
                 OR json_extract(payload_json, '$.remoteChild') IS NOT NULL))",
            [thread_id],
            |row| row.get(0),
        )
        .map_err(sql)
}

/// `queued-run.reorder`.
pub fn decide_queued_reorder(
    connection: &Connection,
    cmd: &Cmd<'_>,
    now: &str,
) -> Result<Plan, Refusal> {
    let run_id = cmd.str("runId").unwrap_or_default();
    let before = cmd.str("beforeRunId");
    let queued = queued_in_delivery_order(connection, cmd.thread_id)?;
    let id = |run: &Value| str_field(run, "id").unwrap_or_default().to_owned();
    let Some((moving, automatic)) = queued.iter().find(|(run, _)| id(run) == run_id) else {
        return refuse(format!("Run {run_id} is not queued."));
    };
    if *automatic {
        return refuse("Automatic completion deliveries cannot be reordered.");
    }
    if let Some(before) = before
        && queued
            .iter()
            .any(|(run, automatic)| *automatic && id(run) == before)
    {
        return refuse(
            "Queued messages cannot be reordered ahead of automatic completion delivery.",
        );
    }
    let automatic_runs = queued.iter().filter(|(_, a)| *a).map(|(run, _)| run);
    let without_moving: Vec<&Value> = queued
        .iter()
        .filter(|(run, a)| !*a && id(run) != run_id)
        .map(|(run, _)| run)
        .collect();
    let before_index = match before {
        None => without_moving.len(),
        Some(before) => match without_moving.iter().position(|run| id(run) == before) {
            Some(index) => index,
            None => return refuse(format!("Queue target {before} is not queued.")),
        },
    };
    let reordered = automatic_runs
        .chain(without_moving[..before_index].iter().copied())
        .chain(std::iter::once(moving))
        .chain(without_moving[before_index..].iter().copied());
    let mut events = Vec::new();
    for (index, run) in reordered.enumerate() {
        let position = i64::try_from(index + 1).unwrap_or(i64::MAX);
        if run["queuePosition"].as_i64() == Some(position) {
            continue;
        }
        let mut payload = run.clone();
        payload["queuePosition"] = json!(position);
        events.push(
            Event::new(cmd.thread_id, "run.updated", now, payload)
                .run(str_field(run, "id"))
                .node(str_field(run, "rootNodeId"))
                .instance(str_field(run, "providerInstanceId")),
        );
    }
    Ok(Plan {
        events,
        effects: Vec::new(),
    })
}

fn queued_run(connection: &Connection, cmd: &Cmd<'_>) -> Result<Value, Refusal> {
    let run_id = cmd.str("runId").unwrap_or_default();
    read_payload(
        connection,
        "orchestration_v2_projection_runs",
        "run_id",
        run_id,
    )
    .map_err(sql)?
    .filter(|run| run_status(run) == "queued" && str_field(run, "threadId") == Some(cmd.thread_id))
    .ok_or_else(|| Refusal(format!("Run {run_id} is not queued.")))
}

/// `queued-run.cancel`.
pub fn decide_queued_cancel(
    connection: &Connection,
    cmd: &Cmd<'_>,
    now: &str,
) -> Result<Plan, Refusal> {
    let run = queued_run(connection, cmd)?;
    let mut events = Vec::new();
    let wake = CancelledWake::Carried;
    cancel_queued(connection, cmd.thread_id, &run, wake, now, &mut events)?;
    Ok(Plan {
        events,
        effects: Vec::new(),
    })
}

/// What cancelling a queued wake drops: the results it carried, or everything its run is owed.
#[derive(Clone, Copy, PartialEq, Eq)]
enum CancelledWake {
    Carried,
    Cohort,
}

/// `dispatchQueuedRunCancel` for a run known to be queued.
fn cancel_queued(
    connection: &Connection,
    thread_id: &str,
    run: &Value,
    drops: CancelledWake,
    now: &str,
    events: &mut Vec<Event>,
) -> Result<(), Refusal> {
    let message = super::delivery::message_by_id(
        connection,
        str_field(run, "userMessageId").unwrap_or_default(),
    )?;
    if let Some((parent_run_id, task_ids)) = super::cohort::wake_owner(message.as_ref()) {
        let disposal = super::cohort::Disposal {
            disposition: "disposed",
            cancel_queued_wake: false,
            wake_task_ids: (drops == CancelledWake::Carried).then_some(task_ids.as_slice()),
        };
        super::cohort::dispose(
            connection,
            thread_id,
            &parent_run_id,
            &disposal,
            now,
            events,
        )?;
    }
    events.extend(queued_cancel_events(connection, thread_id, run, now)?);
    // A cancelled guest send shows the guest it was dismissed, not sent with no reply coming.
    if let Some(guest) = message
        .as_ref()
        .and_then(|message| message.get("context"))
        .and_then(|context| context.get("guest"))
    {
        let thread = load_thread(connection, thread_id)?;
        if let Some(updated) = super::guest_share::after_cancelled_send(&thread, guest, now) {
            events.push(super::guest_share::cancelled_send_event(
                thread_id, now, updated,
            ));
        }
    }
    Ok(())
}

/// `emitQueuedRunCancellation`: the queued run, its attempt and its root node end cancelled.
pub fn queued_cancel_events(
    connection: &Connection,
    thread_id: &str,
    run: &Value,
    now: &str,
) -> Result<Vec<Event>, Refusal> {
    let run_id = str_field(run, "id").unwrap_or_default().to_owned();
    let node_id = str_field(run, "rootNodeId").map(str::to_owned);
    let instance = str_field(run, "providerInstanceId").map(str::to_owned);
    let tag = |event: Event| {
        event
            .run(Some(&run_id))
            .node(node_id.as_deref())
            .instance(instance.as_deref())
    };
    let cancel = |mut value: Value| {
        value["status"] = json!("cancelled");
        value["completedAt"] = json!(now);
        value
    };
    let mut payload = run.clone();
    payload["status"] = json!("cancelled");
    payload["queuePosition"] = Value::Null;
    payload["completedAt"] = json!(now);
    let mut events = vec![tag(Event::new(thread_id, "run.updated", now, payload))];
    if let Some(attempt) = read_payload(
        connection,
        "orchestration_v2_projection_run_attempts",
        "attempt_id",
        str_field(run, "activeAttemptId").unwrap_or_default(),
    )
    .map_err(sql)?
    {
        events.push(tag(Event::new(
            thread_id,
            "run-attempt.updated",
            now,
            cancel(attempt),
        )));
    }
    if let Some(root) = read_payload(
        connection,
        "orchestration_v2_projection_nodes",
        "node_id",
        node_id.as_deref().unwrap_or_default(),
    )
    .map_err(sql)?
    {
        events.push(tag(Event::new(
            thread_id,
            "node.updated",
            now,
            cancel(root),
        )));
    }
    Ok(events)
}

/// `worktreeSetupPending`: a run that never started because its worktree failed holds the queue.
pub(super) fn worktree_setup_pending(thread: &Value, runs: &[Value]) -> bool {
    is_null(thread, "worktreePath")
        && runs.iter().any(|run| {
            matches!(run_status(run), "failed" | "interrupted")
                && is_null(run, "startedAt")
                && run.pointer("/workspacePreparation/type") == Some(&json!("worktree"))
        })
}

/// `queued-run.edit`.
pub fn decide_queued_edit(
    connection: &Connection,
    cmd: &Cmd<'_>,
    settings: &Map<String, Value>,
    now: &str,
) -> Result<Plan, Refusal> {
    let run_id = cmd.str("runId").unwrap_or_default();
    let text = cmd.str("text").unwrap_or_default();
    let attachments_empty = cmd
        .get("attachments")
        .and_then(Value::as_array)
        .is_none_or(Vec::is_empty);
    let run = queued_run(connection, cmd)?;
    let message = read_payload(
        connection,
        "orchestration_v2_projection_messages",
        "message_id",
        str_field(&run, "userMessageId").unwrap_or_default(),
    )
    .map_err(sql)?
    .ok_or_else(|| Refusal(format!("Queued run {run_id} has no user message.")))?;
    let keeps_attachments = cmd.get("attachments").is_none()
        && message["attachments"]
            .as_array()
            .is_some_and(|a| !a.is_empty());
    if text.trim().is_empty() && attachments_empty && !keeps_attachments {
        return refuse(format!(
            "Queued run {run_id} cannot be edited to an empty message."
        ));
    }
    if message.get("delegatedCompletion").is_some() || message.get("notification").is_some() {
        return refuse("Automatic completion deliveries cannot be edited.");
    }
    if message
        .get("context")
        .and_then(|c| c.get("guest"))
        .is_some()
    {
        return refuse("A guest's message cannot be edited. Cancel it instead.");
    }
    let thread = load_thread(connection, cmd.thread_id)?;
    let selection = match cmd.get("modelSelection") {
        Some(selection) => selection,
        None if super::queued_start::follows_current_conversation(&message) => {
            &thread["modelSelection"]
        }
        None => &run["modelSelection"],
    };
    let sent = cmd.get("attachments").unwrap_or(&message["attachments"]);
    super::goal_command::ensure_supported(
        settings,
        str_field(selection, "instanceId").unwrap_or_default(),
        text,
        sent.as_array().map_or(0, Vec::len),
    )?;
    let node_id = str_field(&run, "rootNodeId").map(str::to_owned);
    let instance_of = |run: &Value| str_field(run, "providerInstanceId").map(str::to_owned);
    let mut events = Vec::new();
    if let Some(selection) = cmd.get("modelSelection") {
        let mut payload = run.clone();
        payload["modelSelection"] = selection.clone();
        payload["providerInstanceId"] = or_null(selection, "instanceId");
        let instance = instance_of(&payload);
        events.push(
            Event::new(cmd.thread_id, "run.updated", now, payload)
                .run(Some(run_id))
                .node(node_id.as_deref())
                .instance(instance.as_deref()),
        );
    }
    let mut edited = message.clone();
    edited["text"] = json!(text);
    if let Some(attachments) = cmd.get("attachments") {
        edited["attachments"] = attachments.clone();
    }
    if let Some(context) = cmd.get("context") {
        edited["context"] = context.clone();
    }
    if cmd.get("modelSelection").is_some()
        && let Value::Object(object) = &mut edited
    {
        object.remove("followsThreadSelection");
    }
    edited["updatedAt"] = json!(now);
    let instance = cmd
        .get("modelSelection")
        .and_then(|s| str_field(s, "instanceId"))
        .map(str::to_owned)
        .or_else(|| instance_of(&run));
    events.push(
        Event::new(cmd.thread_id, "message.updated", now, edited)
            .run(Some(run_id))
            .node(node_id.as_deref())
            .instance(instance.as_deref()),
    );
    let mut effects = Vec::new();
    if let Some(new) = cmd.get("attachments").and_then(Value::as_array) {
        let kept: Vec<&Value> = new.iter().filter_map(|a| a.get("id")).collect();
        let dropped: Vec<Value> = message["attachments"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|a| a.get("id"))
            .filter(|id| !kept.contains(id))
            .cloned()
            .collect();
        if !dropped.is_empty() {
            effects.push(cmd.effect(
                "attachment.cleanup",
                json!({"type": "attachment.cleanup", "attachmentIds": dropped, "skipReferenced": true}),
            ));
        }
    }
    Ok(Plan { events, effects })
}

/// `queue.resume` and `queued-run.start`: releases held queued runs (a started one moves to the
/// front); the start follows the commit.
pub fn decide_queue_resume(
    connection: &Connection,
    cmd: &Cmd<'_>,
    now: &str,
) -> Result<Plan, Refusal> {
    let thread = load_thread(connection, cmd.thread_id)?;
    if !is_null(&thread, "archivedAt") || !is_null(&thread, "deletedAt") {
        return refuse(format!("Thread {} is not active.", cmd.thread_id));
    }
    let all_runs = runs(connection, cmd.thread_id)?;
    let queued: Vec<Value> = all_runs
        .iter()
        .filter(|run| run_status(run) == "queued")
        .cloned()
        .collect();
    let mut message_order: Vec<String> = Vec::new();
    if cmd.kind == "queued-run.start" {
        let selected_id = cmd.str("runId").unwrap_or_default();
        let selected = queued
            .iter()
            .find(|run| str_field(run, "id") == Some(selected_id));
        let message = match selected {
            Some(run) => read_payload(
                connection,
                "orchestration_v2_projection_messages",
                "message_id",
                str_field(run, "userMessageId").unwrap_or_default(),
            )
            .map_err(sql)?
            .filter(|message| str_field(message, "role") == Some("user")),
            None => None,
        };
        if message.is_none_or(|message| queue_lane(Some(&message)) != 2)
            || all_runs.iter().any(is_active_run)
        {
            return refuse(
                "A queued user message can only be sent now while the thread is stopped.",
            );
        }
        message_order.push(selected_id.to_owned());
        message_order.extend(
            queued_in_delivery_order(connection, cmd.thread_id)?
                .into_iter()
                .filter(|(run, automatic)| !automatic && str_field(run, "id") != Some(selected_id))
                .map(|(run, _)| str_field(&run, "id").unwrap_or_default().to_owned()),
        );
    }
    if worktree_setup_pending(&thread, &all_runs) {
        return refuse("Retry worktree setup or choose a workspace before resuming the queue.");
    }
    let mut events = Vec::new();
    for mut run in queued {
        run["queueHeld"] = json!(false);
        if let Some(position) = message_order
            .iter()
            .position(|id| str_field(&run, "id") == Some(id))
        {
            run["queuePosition"] = json!(position + 1);
        }
        let run_id = str_field(&run, "id").map(str::to_owned);
        let instance = str_field(&run, "providerInstanceId").map(str::to_owned);
        events.push(
            Event::new(cmd.thread_id, "run.updated", now, run)
                .run(run_id.as_deref())
                .instance(instance.as_deref()),
        );
    }
    if events.is_empty() {
        events.push(Event::new(
            cmd.thread_id,
            "thread.metadata-updated",
            now,
            canonical_thread(thread),
        ));
    }
    Ok(Plan {
        events,
        effects: Vec::new(),
    })
}
