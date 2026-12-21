//! `scheduledTasks/ScheduledTaskService.ts`: tasks that start or continue a thread on a schedule,
//! the scheduler that fires them, and the `scheduledTasks.*` RPCs. Rows live in the shared
//! `scheduled_tasks` table, so the Node and Rust servers read each other's tasks. Webhook tasks
//! run when `/api/hooks` receives a request ([`webhook`]).

use std::collections::HashSet;
use std::sync::Mutex;
use std::time::Duration;

use base64::Engine as _;
use rusqlite::{Connection, OptionalExtension, Row, params};
use serde_json::{Map, Value, json};
use tokio::sync::broadcast;

use crate::SharedState;
use crate::host::managed_policy;
use crate::orchestration::engine::CommitError;
use crate::orchestration::str_field;
use crate::time::{format_iso, now_ms};

pub mod rpc;
pub mod schedule;
pub mod webhook;
pub mod webhook_template;

use schedule::{
    current_fixed_time_slot, is_missed_fixed_time_run, is_same_schedule, next_scheduled_run_at,
    parse_instant,
};

/// The scheduler's tick (`Scheduler`).
const TICK: Duration = Duration::from_secs(5);
/// `DUE_HINT_MAX_AGE_MS`.
const DUE_HINT_MAX_AGE_MS: i64 = 10 * 60 * 1000;
/// `RUN_OUTCOME_WAIT_MS`.
const RUN_OUTCOME_WAIT: Duration = Duration::from_secs(24 * 60 * 60);
const HELD_OCCURRENCE_ERROR: &str = "A previous occurrence is held in the thread queue. Resume or remove it to run this task again.";
const RESTART_INTERRUPTED: &str = "Run was interrupted by a server restart.";

/// `ScheduledTaskError`.
#[derive(Debug, Clone)]
pub struct TaskError {
    pub message: String,
    pub task_id: Option<String>,
}

impl TaskError {
    fn new(message: impl Into<String>, task_id: Option<&str>) -> Self {
        Self {
            message: message.into(),
            task_id: task_id.map(str::to_owned),
        }
    }

    pub fn to_wire(&self) -> Value {
        let mut error = json!({"_tag": "ScheduledTaskError", "message": self.message});
        if let Some(id) = &self.task_id {
            error["taskId"] = json!(id);
        }
        error
    }
}

type TaskResult<T> = Result<T, TaskError>;

#[derive(Default)]
struct DueHint {
    version: u64,
    hint: Option<(i64, i64)>,
}

/// What the service keeps between calls.
pub struct ScheduledTasks {
    changes: broadcast::Sender<()>,
    active_runs: Mutex<HashSet<String>>,
    due: Mutex<DueHint>,
    webhooks: webhook::WebhookState,
}

impl Default for ScheduledTasks {
    fn default() -> Self {
        Self {
            changes: broadcast::channel(16).0,
            active_runs: Mutex::default(),
            due: Mutex::default(),
            webhooks: webhook::WebhookState::default(),
        }
    }
}

fn locked<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

impl ScheduledTasks {
    /// `notifyChanged`: invalidates the due hint and wakes list subscribers.
    pub fn notify_changed(&self) {
        {
            let mut due = locked(&self.due);
            due.version += 1;
            due.hint = None;
        }
        let _ = self.changes.send(());
    }

    pub fn subscribe(&self) -> broadcast::Receiver<()> {
        self.changes.subscribe()
    }
}

fn service(state: &SharedState) -> &ScheduledTasks {
    &state.mcp.tools.scheduled
}

const COLUMNS: &str = "task_id, title, prompt, enabled, schedule_json, project_id, thread_id, \
    thread_mode, workspace_strategy_json, model_selection_json, runtime_mode, interaction_mode, \
    created_by, creation_source, created_at, updated_at, next_run_at, last_run_at, \
    last_run_status, last_run_error, run_count, gate_script, webhook_token, webhook_secret";

/// A stored row, with the webhook credentials the task itself does not expose.
#[derive(Debug, Clone)]
struct Stored {
    task: Value,
    webhook_token: Option<String>,
    webhook_secret: Option<String>,
}

fn reorder(value: &Value, keys: &[&str]) -> Value {
    let Value::Object(fields) = value else {
        return value.clone();
    };
    let mut out = Map::new();
    for key in keys {
        if let Some(v) = fields.get(*key) {
            out.insert((*key).to_owned(), v.clone());
        }
    }
    Value::Object(out)
}

/// `ScheduledTaskSchedule` in schema order (the encoded form clients receive).
pub fn encode_schedule(schedule: &Value) -> Value {
    match str_field(schedule, "type") {
        Some("interval") => reorder(schedule, &["type", "everyMs"]),
        Some("fixed_time") => reorder(schedule, &["type", "timeOfDay", "weekdays"]),
        Some("once") => reorder(schedule, &["type", "runAt"]),
        Some("webhook") => {
            let mut out = reorder(
                schedule,
                &[
                    "type",
                    "signature",
                    "maxDeliveryAgeMinutes",
                    "dedupe",
                    "filters",
                ],
            );
            if let Some(signature) = schedule.get("signature").filter(|s| s.is_object()) {
                out["signature"] = reorder(signature, &["header", "encoding", "prefix"]);
            }
            if let Some(dedupe) = schedule.get("dedupe").filter(|s| s.is_object()) {
                out["dedupe"] = reorder(
                    dedupe,
                    &["replayKey", "coalesceKey", "coalesceWindowSeconds"],
                );
            }
            if let Some(Value::Array(filters)) = schedule.get("filters") {
                out["filters"] = Value::Array(
                    filters
                        .iter()
                        .map(|filter| reorder(filter, &["path", "op", "value"]))
                        .collect(),
                );
            }
            out
        }
        _ => schedule.clone(),
    }
}

/// `scheduledTaskThreadMode`.
pub fn thread_mode(task: &Value) -> &str {
    str_field(task, "threadMode").unwrap_or(if task["threadId"].is_null() {
        "new_thread"
    } else {
        "continue"
    })
}

fn webhook_path(task_id: &str, token: &str) -> String {
    format!(
        "/api/hooks/{}/{token}",
        crate::mcp::tools::threads::uri_component(task_id)
    )
}

fn read_row(row: &Row<'_>) -> rusqlite::Result<Option<Stored>> {
    let text = |index: usize| row.get::<_, Option<String>>(index);
    let parse = |index: usize| -> rusqlite::Result<Option<Value>> {
        Ok(text(index)?.and_then(|t| serde_json::from_str(&t).ok()))
    };
    let (Some(schedule), Some(workspace), Some(model)) = (parse(4)?, parse(8)?, parse(9)?) else {
        return Ok(None);
    };
    let task_id: String = row.get(0)?;
    let webhook_token = text(22)?;
    let webhook_secret = text(23)?;
    let mut task = Map::new();
    task.insert("id".into(), json!(task_id));
    task.insert("title".into(), json!(row.get::<_, String>(1)?));
    task.insert("prompt".into(), json!(row.get::<_, String>(2)?));
    task.insert("enabled".into(), json!(row.get::<_, i64>(3)? == 1));
    task.insert("schedule".into(), encode_schedule(&schedule));
    task.insert("projectId".into(), json!(row.get::<_, String>(5)?));
    task.insert("threadId".into(), json!(text(6)?));
    task.insert("threadMode".into(), json!(text(7)?));
    task.insert("workspaceStrategy".into(), workspace);
    task.insert("modelSelection".into(), model);
    task.insert("runtimeMode".into(), json!(row.get::<_, String>(10)?));
    task.insert("interactionMode".into(), json!(row.get::<_, String>(11)?));
    task.insert("createdBy".into(), json!(row.get::<_, String>(12)?));
    task.insert("creationSource".into(), json!(row.get::<_, String>(13)?));
    task.insert("createdAt".into(), json!(row.get::<_, String>(14)?));
    task.insert("updatedAt".into(), json!(row.get::<_, String>(15)?));
    task.insert("nextRunAt".into(), json!(text(16)?));
    task.insert("lastRunAt".into(), json!(text(17)?));
    task.insert("lastRunStatus".into(), json!(row.get::<_, String>(18)?));
    task.insert("lastRunError".into(), json!(text(19)?));
    task.insert("runCount".into(), json!(row.get::<_, i64>(20)?));
    if let Some(gate) = text(21)? {
        task.insert("gateScript".into(), json!(gate));
    }
    if schedule["type"] == "webhook"
        && let Some(token) = &webhook_token
    {
        task.insert(
            "webhook".into(),
            json!({
                "path": webhook_path(&task_id, token),
                // Filled in by `with_url`.
                "url": null,
                "hasSecret": webhook_secret.is_some(),
            }),
        );
    }
    // Existing webhook tasks stay stored but report why they do not run.
    if schedule["type"] == "webhook"
        && let Some(denial) = managed_policy::capability_denial("webhookTasks")
    {
        task.insert("blockedByPolicy".into(), json!(denial));
    }
    Ok(Some(Stored {
        task: Value::Object(task),
        webhook_token,
        webhook_secret,
    }))
}

fn select_all(connection: &Connection) -> rusqlite::Result<Vec<Stored>> {
    let mut statement = connection.prepare(&format!(
        "SELECT {COLUMNS} FROM scheduled_tasks ORDER BY created_at DESC, task_id ASC"
    ))?;
    let rows = statement
        .query_map([], read_row)?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows.into_iter().flatten().collect())
}

fn select_one(connection: &Connection, id: &str) -> rusqlite::Result<Option<Stored>> {
    connection
        .query_row(
            &format!("SELECT {COLUMNS} FROM scheduled_tasks WHERE task_id = ?1"),
            [id],
            read_row,
        )
        .optional()
        .map(Option::flatten)
}

async fn read<T: Send + 'static>(
    state: &SharedState,
    message: &'static str,
    task_id: Option<&str>,
    read: impl FnOnce(&Connection) -> rusqlite::Result<T> + Send + 'static,
) -> TaskResult<T> {
    state
        .read(read)
        .await
        .map_err(|_| TaskError::new(message, task_id))
}

async fn write<T: Send + 'static>(
    state: &SharedState,
    message: &'static str,
    task_id: Option<&str>,
    write: impl FnOnce(&Connection) -> rusqlite::Result<T> + Send + 'static,
) -> TaskResult<T> {
    state
        .write(write)
        .await
        .map_err(|_| TaskError::new(message, task_id))
}

/// `webhookEndpoint`'s `url`: the task's address at the relay, while T3 Connect is linked.
fn with_url(base: Option<&str>, mut task: Value) -> Value {
    if let Some(base) = base
        && let Some(path) = task["webhook"]["path"].as_str()
        && let Some(hook) = path.strip_prefix("/api/hooks/")
    {
        task["webhook"]["url"] = json!(format!("{base}/{hook}"));
    }
    task
}

/// `list`: every task, newest first, and the zone fixed times use.
pub async fn list(state: &SharedState) -> TaskResult<Value> {
    let rows = read(state, "Could not list schedule tasks.", None, select_all).await?;
    let base = webhook::relay_hook_base_url(&state.config.secrets_dir());
    Ok(json!({
        "tasks": rows
            .into_iter()
            .map(|row| with_url(base.as_deref(), row.task))
            .collect::<Vec<_>>(),
        "timeZone": schedule::local_zone_name(),
    }))
}

/// `findTask`.
pub async fn find(state: &SharedState, id: &str) -> TaskResult<Option<Value>> {
    Ok(find_stored(state, id).await?.map(|row| {
        let base = row
            .webhook_token
            .as_ref()
            .and_then(|_| webhook::relay_hook_base_url(&state.config.secrets_dir()));
        with_url(base.as_deref(), row.task)
    }))
}

async fn find_stored(state: &SharedState, id: &str) -> TaskResult<Option<Stored>> {
    let key = id.to_owned();
    read(state, "Could not load schedule task.", Some(id), move |c| {
        select_one(c, &key)
    })
    .await
}

/// `findSettled`: like [`find`], but waits out a run in progress.
pub async fn find_settled(state: &SharedState, id: &str) -> TaskResult<Option<Value>> {
    let mut changes = service(state).subscribe();
    loop {
        let task = find(state, id).await?;
        if task
            .as_ref()
            .is_none_or(|t| t["lastRunStatus"] != "running")
        {
            return Ok(task);
        }
        if changes.recv().await.is_err() {
            changes = service(state).subscribe();
        }
    }
}

async fn load(state: &SharedState, id: &str) -> TaskResult<Value> {
    find(state, id)
        .await?
        .ok_or_else(|| TaskError::new("Schedule task not found.", Some(id)))
}

/// `nextRunAt`: none while paused, or when the schedule has no later run.
fn next_run_at(enabled: bool, schedule: &Value, from: i64) -> Option<i64> {
    if !enabled {
        return None;
    }
    next_scheduled_run_at(schedule, from).filter(|ms| format_iso_checked(*ms).is_some())
}

/// Dates past year 9999 do not encode back as four-digit years.
fn format_iso_checked(ms: i64) -> Option<String> {
    (-62_167_219_200_000..253_402_300_800_000)
        .contains(&ms)
        .then(|| format_iso(ms))
}

fn iso_opt(ms: Option<i64>) -> Option<String> {
    ms.and_then(format_iso_checked)
}

/// `nextRunAfterRun`.
fn next_run_after_run(task: &Value, last_run_at: Option<&str>, now: i64) -> Option<i64> {
    let enabled = task["enabled"] == true;
    let schedule = &task["schedule"];
    match last_run_at.and_then(parse_instant) {
        None => next_run_at(enabled, schedule, now),
        Some(started) if schedule["type"] == "once" => next_run_at(enabled, schedule, started),
        Some(started) => next_run_at(enabled, schedule, started.max(now)),
    }
}

fn random_token() -> TaskResult<String> {
    let mut bytes = [0u8; 32];
    getrandom::fill(&mut bytes)
        .map_err(|_| TaskError::new("Could not generate webhook token.", None))?;
    Ok(base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes))
}

/// `scheduledTaskIdForCommand`.
pub fn task_id_for_command(command_id: &str) -> String {
    format!("scheduled-task:{command_id}")
}

/// `resolveThreadMode`.
fn resolve_thread_mode(input: &Value, existing: Option<&Value>) -> String {
    if let Some(mode) = str_field(input, "threadMode") {
        return mode.to_owned();
    }
    let stored = existing.map_or("new_thread", thread_mode);
    if stored == "new_thread" && input["threadId"].is_string() {
        "continue".into()
    } else {
        stored.into()
    }
}

/// `requireDestinationThread`.
async fn require_destination_thread(
    state: &SharedState,
    thread_id: &str,
    project_id: &str,
    task_id: &str,
) -> TaskResult<()> {
    let shell = crate::mcp::tools::access::shell(state, thread_id)
        .await
        .map_err(|_| TaskError::new("Could not read the destination thread.", Some(task_id)))?;
    let Some(shell) = shell else {
        return Err(TaskError::new(
            "That thread no longer exists.",
            Some(task_id),
        ));
    };
    if !shell["archivedAt"].is_null() {
        return Err(TaskError::new(
            "That thread is archived. Unarchive it or pick another destination.",
            Some(task_id),
        ));
    }
    if shell["projectId"] != project_id {
        return Err(TaskError::new(
            "That thread belongs to a different project.",
            Some(task_id),
        ));
    }
    Ok(())
}

async fn project_root(state: &SharedState, project_id: &str) -> Option<String> {
    let id = project_id.to_owned();
    state
        .read(move |connection| crate::orchestration::runtime::read_project_row(connection, &id))
        .await
        .ok()
        .flatten()
        .filter(|project| project["deletedAt"].is_null())
        .and_then(|project| str_field(&project, "workspaceRoot").map(str::to_owned))
}

async fn is_git_repository(root: &str) -> bool {
    tokio::process::Command::new("git")
        .args(["-C", root, "rev-parse", "--is-inside-work-tree"])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .await
        .is_ok_and(|status| status.success())
}

/// `resolveWorkspaceStrategy`: a folder that is not a Git repository, Scratch included, runs in
/// its root.
async fn resolve_workspace_strategy(
    state: &SharedState,
    project_id: &str,
    strategy: &Value,
) -> Value {
    if strategy["type"] != "worktree" {
        return strategy.clone();
    }
    let scratch = crate::mcp::tools::project_write::is_scratch_project(state, project_id).await;
    let no_repositories = strategy["repositories"]
        .as_array()
        .is_none_or(Vec::is_empty);
    let non_git = no_repositories
        && match project_root(state, project_id).await {
            Some(root) => !is_git_repository(&root).await,
            None => false,
        };
    if scratch || non_git {
        json!({"type": "root"})
    } else {
        strategy.clone()
    }
}

/// `upsert`: creates or saves a task (`ScheduledTaskUpsertInput`).
pub async fn upsert(state: &SharedState, input: &Value) -> TaskResult<Value> {
    let enabled = input["enabled"] == true;
    // A webhook task the policy blocks can still be edited while it is off.
    if enabled
        && input["schedule"]["type"] == "webhook"
        && let Some(denial) = managed_policy::capability_denial("webhookTasks")
    {
        return Err(TaskError::new(denial, str_field(input, "id")));
    }
    let now = now_ms();
    let id = match (str_field(input, "id"), str_field(input, "commandId")) {
        (Some(id), _) => id.to_owned(),
        (None, Some(command)) => task_id_for_command(command),
        (None, None) => format!("scheduled-task:{}", uuid::Uuid::new_v4()),
    };
    let existing = find_stored(state, &id).await?;
    let existing_task = existing.as_ref().map(|row| &row.task);
    let mode = resolve_thread_mode(input, existing_task);
    let kept_thread = match str_field(input, "threadId") {
        Some(thread) => Some(thread.to_owned()),
        None if input["unbindThread"] == true => None,
        None => existing_task.and_then(|t| str_field(t, "threadId").map(str::to_owned)),
    };
    let project_id = str_field(input, "projectId").unwrap_or_default().to_owned();
    let moved_off_thread = existing_task.is_some_and(|task| {
        task["projectId"] != project_id.as_str()
            && kept_thread.as_deref() == str_field(task, "threadId")
    });
    let thread_id = if mode == "new_thread" || moved_off_thread {
        None
    } else {
        kept_thread
    };
    if let Some(thread) = &thread_id
        && existing_task.and_then(|t| str_field(t, "threadId")) != Some(thread.as_str())
    {
        require_destination_thread(state, thread, &project_id, &id).await?;
    }
    // A task bound to a thread runs in that thread's mode, which its commands are checked for.
    if enabled
        && thread_id.is_none()
        && let Some(denial) =
            managed_policy::runtime_mode_denial(str_field(input, "runtimeMode").unwrap_or_default())
    {
        return Err(TaskError::new(denial, Some(&id)));
    }
    let requested = &input["schedule"];
    let schedule = match str_field(requested, "type") {
        Some("webhook") => {
            let existing_schedule = existing_task.map(|t| &t["schedule"]);
            let existing_webhook = existing_schedule.filter(|s| s["type"] == "webhook");
            let mut out = json!({"type": "webhook"});
            out["signature"] = match requested.get("signature").filter(|s| s.is_object()) {
                None => Value::Null,
                Some(signature) => json!({
                    "header": str_field(signature, "header").unwrap_or_default().to_lowercase(),
                    "encoding": signature["encoding"],
                    "prefix": signature["prefix"],
                }),
            };
            out["maxDeliveryAgeMinutes"] = requested
                .get("maxDeliveryAgeMinutes")
                .cloned()
                .unwrap_or(Value::Null);
            match requested.get("dedupe").filter(|d| !d.is_null()) {
                Some(dedupe) => out["dedupe"] = dedupe.clone(),
                None => {
                    if let Some(dedupe) = existing_webhook
                        .and_then(|s| s.get("dedupe"))
                        .filter(|d| !d.is_null())
                    {
                        out["dedupe"] = dedupe.clone();
                    }
                }
            }
            let filters = requested
                .get("filters")
                .filter(|f| !f.is_null())
                .or_else(|| existing_webhook.and_then(|s| s.get("filters")));
            if let Some(filters) = filters.filter(|f| f.as_array().is_some_and(|a| !a.is_empty())) {
                out["filters"] = filters.clone();
            }
            out
        }
        Some("once") => json!({
            "type": "once",
            "runAt": str_field(requested, "runAt")
                .and_then(parse_instant)
                .map(format_iso)
                .unwrap_or_default(),
        }),
        _ => requested.clone(),
    };
    let (webhook_token, webhook_secret, secret_changed) = if schedule["type"] == "webhook" {
        let token = match existing.as_ref().and_then(|row| row.webhook_token.clone()) {
            Some(token) => token,
            None => random_token()?,
        };
        let signature = requested.get("signature").filter(|s| s.is_object());
        if signature.is_some_and(|s| s.get("secretRef").is_some_and(|r| !r.is_null())) {
            return Err(TaskError::new(
                "That secret request was not found. Ask for the secret again.",
                Some(&id),
            ));
        }
        let provided = signature
            .and_then(|s| str_field(s, "secret"))
            .map(str::to_owned);
        let secret = match signature {
            None => None,
            Some(_) => provided
                .clone()
                .or_else(|| existing.as_ref().and_then(|row| row.webhook_secret.clone())),
        };
        let changed = signature.is_none() || provided.is_some() || existing.is_none();
        if signature.is_some() && secret.is_none() {
            return Err(TaskError::new(
                "A webhook signature check needs a signing secret.",
                Some(&id),
            ));
        }
        (Some(token), secret, changed)
    } else {
        (None, None, true)
    };
    let project_for_strategy = project_id.clone();
    let workspace_strategy =
        resolve_workspace_strategy(state, &project_for_strategy, &input["workspaceStrategy"]).await;
    let schedule_unchanged = existing_task.is_some_and(|task| {
        (task["enabled"] == true) == enabled && is_same_schedule(&task["schedule"], &schedule)
    });
    if !schedule_unchanged
        && enabled
        && schedule["type"] == "once"
        && next_run_at(enabled, &schedule, now).is_none()
    {
        return Err(TaskError::new(
            "The run time has passed. Pick a time in the future.",
            Some(&id),
        ));
    }
    let gate_script = match input.get("gateScript") {
        None => existing_task
            .and_then(|t| str_field(t, "gateScript"))
            .map(str::to_owned),
        Some(Value::Null) => None,
        Some(value) => value.as_str().map(str::to_owned),
    };
    let created_by = existing_task
        .and_then(|t| str_field(t, "createdBy"))
        .or_else(|| str_field(input, "createdBy"))
        .unwrap_or("user")
        .to_owned();
    let creation_source = str_field(input, "creationSource")
        .unwrap_or("web")
        .to_owned();
    let created_at = existing_task
        .and_then(|t| str_field(t, "createdAt"))
        .map_or_else(|| format_iso(now), str::to_owned);
    let next = if schedule_unchanged {
        existing_task
            .and_then(|t| str_field(t, "nextRunAt"))
            .map(str::to_owned)
    } else {
        iso_opt(next_run_at(enabled, &schedule, now))
    };
    let last_run_at = existing_task
        .and_then(|t| str_field(t, "lastRunAt"))
        .map(str::to_owned);
    let last_run_status = existing_task
        .and_then(|t| str_field(t, "lastRunStatus"))
        .unwrap_or("never")
        .to_owned();
    let last_run_error = existing_task
        .and_then(|t| str_field(t, "lastRunError"))
        .map(str::to_owned);
    let run_count = existing_task
        .and_then(|t| t["runCount"].as_i64())
        .unwrap_or(0);
    let kept_schedule = schedule_unchanged
        .then(|| existing_task.map(|t| t["schedule"].to_string()))
        .flatten();
    let unbound = if thread_id.is_none() && input["unbindThread"] == true {
        existing_task.and_then(|t| str_field(t, "threadId").map(str::to_owned))
    } else {
        None
    };
    let require_existing = input["requireExisting"] == true;
    let row = vec![
        json!(id),
        input["title"].clone(),
        input["prompt"].clone(),
        json!(i64::from(enabled)),
        json!(schedule.to_string()),
        json!(project_id),
        json!(thread_id),
        json!(mode),
        json!(workspace_strategy.to_string()),
        json!(input["modelSelection"].to_string()),
        input["runtimeMode"].clone(),
        input["interactionMode"].clone(),
        json!(created_by),
        json!(creation_source),
        json!(created_at),
        json!(format_iso(now)),
        json!(next),
        json!(last_run_at),
        json!(last_run_status),
        json!(last_run_error),
        json!(run_count),
        json!(gate_script),
        json!(webhook_token),
        json!(webhook_secret),
    ];
    let task_id = id.clone();
    let saved = write(
        state,
        "Could not save schedule task.",
        Some(&id),
        move |c| {
            let mut values: Vec<rusqlite::types::Value> = row.iter().map(sql_value).collect();
            values.push(rusqlite::types::Value::Integer(i64::from(
                !require_existing,
            )));
            values.push(rusqlite::types::Value::Text(task_id.clone()));
            values.push(unbound.map_or(rusqlite::types::Value::Null, rusqlite::types::Value::Text));
            values.push(rusqlite::types::Value::Integer(i64::from(
                kept_schedule.is_some(),
            )));
            values.push(
                kept_schedule.map_or(rusqlite::types::Value::Null, rusqlite::types::Value::Text),
            );
            values.push(rusqlite::types::Value::Integer(i64::from(secret_changed)));
            c.query_row(SAVE_SQL, rusqlite::params_from_iter(values), |_| Ok(()))
                .optional()
                .map(|saved| saved.is_some())
        },
    )
    .await?;
    if !saved {
        return Err(TaskError::new("Schedule task not found.", Some(&id)));
    }
    service(state).notify_changed();
    load(state, &id).await
}

fn sql_value(value: &Value) -> rusqlite::types::Value {
    match value {
        Value::Null => rusqlite::types::Value::Null,
        Value::Bool(flag) => rusqlite::types::Value::Integer(i64::from(*flag)),
        Value::Number(number) => number.as_i64().map_or(
            rusqlite::types::Value::Null,
            rusqlite::types::Value::Integer,
        ),
        Value::String(text) => rusqlite::types::Value::Text(text.clone()),
        other => rusqlite::types::Value::Text(other.to_string()),
    }
}

/// `saveTask`: run-state columns stay with the runs; a save racing a first run keeps its thread.
const SAVE_SQL: &str = "INSERT INTO scheduled_tasks (
      task_id, title, prompt, enabled, schedule_json, project_id, thread_id, thread_mode,
      workspace_strategy_json, model_selection_json, runtime_mode, interaction_mode, created_by,
      creation_source, created_at, updated_at, next_run_at, last_run_at, last_run_status,
      last_run_error, run_count, gate_script, webhook_token, webhook_secret
    )
    SELECT ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?19,
      ?20, ?21, ?22, ?23, ?24
    WHERE ?25 = 1 OR EXISTS (SELECT 1 FROM scheduled_tasks WHERE task_id = ?26)
    ON CONFLICT (task_id) DO UPDATE SET
      title = excluded.title,
      prompt = excluded.prompt,
      enabled = excluded.enabled,
      schedule_json = excluded.schedule_json,
      project_id = excluded.project_id,
      thread_id = CASE
        WHEN excluded.thread_mode = 'new_thread' THEN NULL
        WHEN excluded.project_id != scheduled_tasks.project_id THEN excluded.thread_id
        ELSE COALESCE(excluded.thread_id, NULLIF(scheduled_tasks.thread_id, ?27))
      END,
      thread_mode = excluded.thread_mode,
      workspace_strategy_json = excluded.workspace_strategy_json,
      model_selection_json = excluded.model_selection_json,
      runtime_mode = excluded.runtime_mode,
      interaction_mode = excluded.interaction_mode,
      gate_script = excluded.gate_script,
      updated_at = excluded.updated_at,
      next_run_at = CASE
        WHEN ?28 = 1
          AND scheduled_tasks.schedule_json IN (excluded.schedule_json, ?29)
          AND scheduled_tasks.enabled = excluded.enabled
        THEN scheduled_tasks.next_run_at
        ELSE excluded.next_run_at
      END,
      webhook_token = CASE
        WHEN excluded.webhook_token IS NULL THEN NULL
        ELSE COALESCE(scheduled_tasks.webhook_token, excluded.webhook_token)
      END,
      webhook_secret = CASE
        WHEN ?30 = 1 THEN excluded.webhook_secret
        ELSE scheduled_tasks.webhook_secret
      END
    RETURNING task_id";

/// `setEnabled`.
pub async fn set_enabled(state: &SharedState, id: &str, enabled: bool) -> TaskResult<Value> {
    let existing = load(state, id).await?;
    if (existing["enabled"] == true) == enabled {
        return Ok(existing);
    }
    let schedule = existing["schedule"].clone();
    if enabled {
        let webhook = (schedule["type"] == "webhook")
            .then(|| managed_policy::capability_denial("webhookTasks"))
            .flatten();
        let mode = str_field(&existing, "runtimeMode").unwrap_or_default();
        let denial = webhook.or_else(|| {
            existing["threadId"]
                .is_null()
                .then(|| managed_policy::runtime_mode_denial(mode))
                .flatten()
        });
        if let Some(denial) = denial {
            return Err(TaskError::new(denial, Some(id)));
        }
    }
    let now = now_ms();
    let next = next_run_at(enabled, &schedule, now);
    if enabled && schedule["type"] == "once" && next.is_none() {
        return Err(TaskError::new(
            "The run time has passed. Pick a time in the future.",
            Some(id),
        ));
    }
    let (key, next_iso, now_iso) = (id.to_owned(), iso_opt(next), format_iso(now));
    let at = now_iso.clone();
    let next_value = next_iso.clone();
    let updated = write(
        state,
        "Could not update schedule task.",
        Some(id),
        move |c| {
            c.query_row(
                "UPDATE scheduled_tasks SET enabled = ?1, next_run_at = ?2, updated_at = ?3
             WHERE task_id = ?4 RETURNING task_id",
                params![i64::from(enabled), next_value, at, key],
                |_| Ok(()),
            )
            .optional()
        },
    )
    .await?;
    if updated.is_none() {
        return Err(TaskError::new("Schedule task not found.", Some(id)));
    }
    service(state).notify_changed();
    let mut task = existing;
    task["enabled"] = json!(enabled);
    task["nextRunAt"] = json!(next_iso);
    task["updatedAt"] = json!(now_iso);
    Ok(task)
}

/// `delete`: the task and its webhook deliveries.
pub async fn delete(state: &SharedState, id: &str) -> TaskResult<Value> {
    let key = id.to_owned();
    write(
        state,
        "Could not delete schedule task.",
        Some(id),
        move |c| {
            c.execute(
                "DELETE FROM scheduled_task_webhook_deliveries WHERE task_id = ?1",
                [&key],
            )?;
            c.execute("DELETE FROM scheduled_tasks WHERE task_id = ?1", [&key])
        },
    )
    .await?;
    service(state).webhooks.forget(id);
    service(state).notify_changed();
    Ok(json!({"id": id}))
}

/// `deleteForThread`: tasks still bound to a deleted thread go with it.
pub async fn delete_for_thread(state: &SharedState, thread_id: &str) -> TaskResult<()> {
    let key = thread_id.to_owned();
    let removed = write(
        state,
        "Could not delete thread's schedule tasks.",
        None,
        move |c| {
            c.execute(
                "DELETE FROM scheduled_task_webhook_deliveries
             WHERE task_id IN (SELECT task_id FROM scheduled_tasks WHERE thread_id = ?1)",
                [&key],
            )?;
            c.prepare("DELETE FROM scheduled_tasks WHERE thread_id = ?1 RETURNING task_id")?
                .query_map([&key], |row| row.get::<_, String>(0))?
                .collect::<rusqlite::Result<Vec<_>>>()
        },
    )
    .await?;
    for id in &removed {
        service(state).webhooks.forget(id);
    }
    if !removed.is_empty() {
        service(state).notify_changed();
    }
    Ok(())
}

/// `moveThreadTasks`: tasks bound to moved threads follow them to their new project.
pub async fn move_thread_tasks(
    state: &SharedState,
    thread_ids: Vec<String>,
    project_id: &str,
) -> TaskResult<()> {
    if thread_ids.is_empty() {
        return Ok(());
    }
    let project = project_id.to_owned();
    let moved = write(
        state,
        "Could not move the thread's schedule tasks.",
        None,
        move |c| {
            let mut count = 0;
            for thread in &thread_ids {
                count += c.execute(
                    "UPDATE scheduled_tasks SET project_id = ?1
                 WHERE project_id != ?1 AND thread_id = ?2",
                    params![project, thread],
                )?;
            }
            Ok(count)
        },
    )
    .await?;
    if moved > 0 {
        service(state).notify_changed();
    }
    Ok(())
}

/// `rotateWebhookToken`.
pub async fn rotate_webhook_token(state: &SharedState, id: &str) -> TaskResult<Value> {
    let task = load(state, id).await?;
    if task["schedule"]["type"] != "webhook" {
        return Err(TaskError::new(
            "Only webhook tasks have a URL token.",
            Some(id),
        ));
    }
    let token = random_token()?;
    let (key, created, now) = (
        id.to_owned(),
        str_field(&task, "createdAt").unwrap_or_default().to_owned(),
        format_iso(now_ms()),
    );
    let updated = write(
        state,
        "Could not rotate webhook token.",
        Some(id),
        move |c| {
            c.query_row(
                "UPDATE scheduled_tasks SET webhook_token = ?1, updated_at = ?2
             WHERE task_id = ?3 AND created_at = ?4 RETURNING task_id",
                params![token, now, key, created],
                |_| Ok(()),
            )
            .optional()
        },
    )
    .await?;
    if updated.is_none() {
        return Err(TaskError::new(
            "Schedule task was deleted or replaced.",
            Some(id),
        ));
    }
    service(state).notify_changed();
    load(state, id).await
}

const LEGACY_DELIVERY_OUTCOMES: [&str; 6] = [
    "accepted",
    "dispatch_failed",
    "rejected_signature",
    "disabled",
    "rate_limited",
    "expired",
];

fn delivery_summary(row: &Row<'_>) -> rusqlite::Result<(Value, Value)> {
    let headers: Value = serde_json::from_str(&row.get::<_, String>("headers_json")?)
        .ok()
        .filter(Value::is_object)
        .unwrap_or_else(|| json!({}));
    let outcome: String = row.get("outcome")?;
    let missing: Value = serde_json::from_str(&row.get::<_, String>("missing_fields_json")?)
        .ok()
        .filter(Value::is_array)
        .unwrap_or_else(|| json!([]));
    let summary = json!({
        "id": row.get::<_, String>("delivery_id")?,
        "taskId": row.get::<_, String>("task_id")?,
        "receivedAt": row.get::<_, String>("received_at")?,
        "method": row.get::<_, String>("method")?,
        "contentType": headers.get("content-type").cloned().unwrap_or(Value::Null),
        "bodyBytes": row.get::<_, i64>("body_bytes")?,
        "outcome": outcome,
        "signatureVerified": row.get::<_, i64>("signature_verified")? == 1,
        "pendingWindow": outcome == "accepted" && row.get::<_, i64>("pending_window")? == 1,
        "missingFields": missing,
        "error": row.get::<_, Option<String>>("error")?,
    });
    let detail = json!({
        "query": row.get::<_, String>("query")?,
        "headers": headers,
        "body": row.get::<_, String>("body")?,
        "bodyTruncated": row.get::<_, i64>("body_truncated")? == 1,
        "renderedPrompt": row.get::<_, Option<String>>("rendered_prompt")?,
    });
    Ok((summary, detail))
}

const DELIVERY_SELECT: &str = "SELECT d.*, EXISTS (SELECT 1 FROM scheduled_task_webhook_pending p
      WHERE p.delivery_id = d.delivery_id AND p.state IN ('pending', 'dispatching')) AS pending_window
    FROM scheduled_task_webhook_deliveries d";

/// `listWebhookDeliveries`.
pub async fn list_webhook_deliveries(
    state: &SharedState,
    id: &str,
    any_outcome: bool,
) -> TaskResult<Value> {
    let key = id.to_owned();
    let rows = read(
        state,
        "Could not list webhook deliveries.",
        Some(id),
        move |c| {
            let mut statement = c.prepare(&format!(
                "{DELIVERY_SELECT} WHERE task_id = ?1 ORDER BY received_at DESC, rowid DESC"
            ))?;
            statement
                .query_map([key], delivery_summary)?
                .collect::<rusqlite::Result<Vec<_>>>()
        },
    )
    .await?;
    let deliveries: Vec<Value> = rows
        .into_iter()
        .map(|(summary, _)| summary)
        .filter(|summary| {
            any_outcome
                || LEGACY_DELIVERY_OUTCOMES.contains(&summary["outcome"].as_str().unwrap_or(""))
        })
        .collect();
    Ok(json!({"deliveries": deliveries}))
}

/// `getWebhookDelivery`.
pub async fn get_webhook_delivery(
    state: &SharedState,
    id: &str,
    delivery_id: &str,
    any_outcome: bool,
) -> TaskResult<Value> {
    let (key, delivery) = (id.to_owned(), delivery_id.to_owned());
    let row = read(
        state,
        "Could not load webhook delivery.",
        Some(id),
        move |c| {
            c.query_row(
                &format!("{DELIVERY_SELECT} WHERE task_id = ?1 AND delivery_id = ?2"),
                [key, delivery],
                delivery_summary,
            )
            .optional()
        },
    )
    .await?;
    let Some((summary, detail)) = row.filter(|(summary, _)| {
        any_outcome || LEGACY_DELIVERY_OUTCOMES.contains(&summary["outcome"].as_str().unwrap_or(""))
    }) else {
        return Err(TaskError::new("Webhook delivery not found.", Some(id)));
    };
    let mut delivery = summary;
    if let (Value::Object(fields), Value::Object(more)) = (&mut delivery, detail) {
        fields.extend(more);
    }
    Ok(json!({"delivery": delivery}))
}

/// What a run did: the task as now stored, the thread it went to, and whether dispatch failed.
pub struct RunReport {
    pub task: Value,
    pub thread_id: Option<String>,
    dispatch_failed: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Trigger {
    Scheduled,
    Manual,
    Webhook,
}

impl Trigger {
    fn as_str(self) -> &'static str {
        match self {
            Self::Scheduled => "scheduled",
            Self::Manual => "manual",
            Self::Webhook => "webhook",
        }
    }
}

/// `runNow`.
pub async fn run_now(state: &SharedState, id: &str) -> TaskResult<RunReport> {
    let task = load(state, id).await?;
    if task["schedule"]["type"] == "webhook" {
        return Err(TaskError::new(
            "Webhook tasks run when their URL receives a request.",
            Some(id),
        ));
    }
    run_task(state, task, Trigger::Manual, None).await
}

/// `rescheduleMissedRun`.
async fn reschedule_missed_run(
    state: &SharedState,
    task: &Value,
    now: i64,
    run_error: Option<String>,
) {
    let next = iso_opt(next_run_at(task["enabled"] == true, &task["schedule"], now));
    let values = (
        str_field(task, "id").unwrap_or_default().to_owned(),
        str_field(task, "nextRunAt").map(str::to_owned),
        str_field(task, "lastRunAt").map(str::to_owned),
        str_field(task, "lastRunStatus").map(str::to_owned),
        str_field(task, "lastRunError").map(str::to_owned),
    );
    let at = format_iso(now);
    let updated = state
        .write(move |c| {
            let (id, next_run, last_run, status, error) = values;
            let error_clause = if run_error.is_some() {
                ", last_run_status = CASE WHEN last_run_status IS ?6 AND last_run_error IS ?7
                     THEN 'failed' ELSE last_run_status END,
                   last_run_error = CASE WHEN last_run_status IS ?6 AND last_run_error IS ?7
                     THEN ?8 ELSE last_run_error END"
            } else {
                ""
            };
            let sql = format!(
                "UPDATE scheduled_tasks SET next_run_at = ?1, updated_at = ?2 {error_clause}
                 WHERE task_id = ?3 AND next_run_at IS ?4 AND last_run_at IS ?5
                 RETURNING task_id"
            );
            let mut statement = c.prepare(&sql)?;
            let found = if let Some(run_error) = run_error {
                statement
                    .query_row(
                        params![next, at, id, next_run, last_run, status, error, run_error],
                        |_| Ok(()),
                    )
                    .optional()?
            } else {
                statement
                    .query_row(params![next, at, id, next_run, last_run], |_| Ok(()))
                    .optional()?
            };
            Ok(found.is_some())
        })
        .await
        .unwrap_or(false);
    if updated {
        service(state).notify_changed();
    }
}

/// `checkGate`: `Ok(true)` passed, `Ok(false)` skipped, `Err` could not finish.
async fn check_gate(state: &SharedState, task: &Value, script: &str) -> Result<bool, String> {
    let thread = match str_field(task, "threadId") {
        None => None,
        Some(thread_id) => match crate::mcp::tools::access::shell(state, thread_id).await {
            Ok(Some(shell)) => Some(shell),
            _ => return Err("Could not find the thread for the gate script.".into()),
        },
    };
    let project_id = thread
        .as_ref()
        .and_then(|t| str_field(t, "projectId"))
        .or_else(|| str_field(task, "projectId"))
        .unwrap_or_default()
        .to_owned();
    let root = project_root(state, &project_id).await;
    let worktree = match &thread {
        Some(shell) => str_field(shell, "worktreePath").map(str::to_owned),
        None if task["workspaceStrategy"]["type"] == "existing_worktree" => {
            str_field(&task["workspaceStrategy"], "worktreePath").map(str::to_owned)
        }
        None => None,
    };
    let Some(cwd) = worktree.clone().or_else(|| root.clone()) else {
        return Err("Could not find the project folder for the gate script.".into());
    };
    let run = |folder: String| {
        let script = script.to_owned();
        async move {
            let child = tokio::process::Command::new("/bin/sh")
                .args(["-c", &script])
                .current_dir(&folder)
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .kill_on_drop(true)
                .spawn()?;
            match tokio::time::timeout(Duration::from_secs(60), child.wait_with_output()).await {
                Ok(output) => output.map(|o| Some(o.status.success())),
                Err(_) => Ok(None),
            }
        }
    };
    let result = match run(cwd.clone()).await {
        Err(_) if thread.is_some() && root.as_ref().is_some_and(|r| *r != cwd) => {
            run(root.unwrap_or_default()).await
        }
        other => other,
    };
    match result {
        Err(error) => Err(format!("Gate script could not run: {error}")),
        Ok(None) => Err("Gate script timed out after 60 seconds.".into()),
        Ok(Some(passed)) => Ok(passed),
    }
}

/// `unfinishedOccurrence`: a run of this task still queued (or held) in its bound thread.
async fn unfinished_occurrence(
    state: &SharedState,
    task_id: &str,
    thread_id: &str,
) -> Option<&'static str> {
    let (task, thread) = (task_id.to_owned(), thread_id.to_owned());
    state
        .read(move |c| {
            let mut statement = c.prepare(
                "SELECT json_extract(run.payload_json, '$.queueHeld')
                 FROM orchestration_v2_projection_runs run
                 JOIN orchestration_v2_projection_messages message
                   ON message.message_id = json_extract(run.payload_json, '$.userMessageId')
                 WHERE run.thread_id = ?1 AND json_extract(run.payload_json, '$.status') = 'queued'
                   AND json_extract(message.payload_json, '$.scheduledTaskId') = ?2",
            )?;
            let held: Vec<Option<i64>> = statement
                .query_map([thread, task], |row| row.get(0))?
                .collect::<rusqlite::Result<_>>()?;
            Ok(if held.contains(&Some(1)) {
                Some("held")
            } else if held.is_empty() {
                None
            } else {
                Some("queued")
            })
        })
        .await
        .ok()
        .flatten()
}

fn dispatch_error(error: &CommitError) -> String {
    match error {
        CommitError::Refused(refusal) => refusal.0.clone(),
        other => other.to_string(),
    }
}

/// Starts the run in a new thread (`threadLaunch.launch`), or queues it in the bound one
/// (`threadManagement.sendToThread`, mode `queue`).
async fn dispatch_run(
    state: &SharedState,
    task: &Value,
    prompt: &str,
    command_id: &str,
    message_id: &str,
) -> Result<String, String> {
    let mode = thread_mode(task).to_owned();
    if let Some(thread_id) = str_field(task, "threadId") {
        let shell = crate::mcp::tools::access::shell(state, thread_id)
            .await
            .map_err(|_| "The operation could not be completed.".to_owned())?;
        // A bound thread can move to another project while this fires; the run follows it.
        let Some(shell) = shell else {
            return Err(format!(
                "Thread {thread_id} was not found in project {}.",
                str_field(task, "projectId").unwrap_or_default()
            ));
        };
        if !shell["archivedAt"].is_null() {
            return Err(format!(
                "Thread {thread_id} is archived and cannot receive messages."
            ));
        }
        let mut command = Map::new();
        command.insert("type".into(), json!("message.dispatch"));
        command.insert("commandId".into(), json!(command_id));
        command.insert("threadId".into(), json!(thread_id));
        command.insert("messageId".into(), json!(message_id));
        command.insert("scheduledTaskId".into(), task["id"].clone());
        command.insert("text".into(), json!(prompt));
        command.insert("attachments".into(), json!([]));
        if mode == "fresh_session" {
            command.insert("freshContext".into(), json!(true));
        }
        command.insert("dispatchMode".into(), json!({"type": "queue_after_active"}));
        command.insert("explicitQueue".into(), json!(true));
        command.insert("createdBy".into(), task["createdBy"].clone());
        command.insert("creationSource".into(), task["creationSource"].clone());
        state
            .orchestrator
            .dispatch_json(Value::Object(command))
            .await
            .map_err(|error| dispatch_error(&error))?;
        return Ok(thread_id.to_owned());
    }
    let project_id = str_field(task, "projectId").unwrap_or_default();
    let strategy = resolve_workspace_strategy(state, project_id, &task["workspaceStrategy"]).await;
    let launch = json!({
        "commandId": command_id,
        "creationSource": task["creationSource"],
        "projectId": project_id,
        "title": task["title"],
        "titleRenamed": true,
        "modelSelection": task["modelSelection"],
        "runtimeMode": task["runtimeMode"],
        "interactionMode": task["interactionMode"],
        "workspaceStrategy": strategy,
        "initialMessage": {
            "messageId": message_id,
            "scheduledTaskId": task["id"],
            "text": prompt,
            "attachments": [],
        },
        "createdBy": task["createdBy"],
    });
    if project_root(state, project_id).await.is_none() {
        return Err("Project not found.".into());
    }
    let settings = crate::server_config::read_settings(&state.config.settings_path());
    let instance = str_field(&task["modelSelection"], "instanceId").unwrap_or_default();
    if !crate::server_config::project_instance_enabled(&settings, Some(project_id), instance) {
        return Err(format!(
            "Provider instance \"{instance}\" is disabled for project {project_id}."
        ));
    }
    let launch: t3_protocol::commands::ThreadLaunch =
        serde_json::from_value(launch).map_err(|error| error.to_string())?;
    let launched = state
        .orchestrator
        .launch(launch)
        .await
        .map_err(|error| dispatch_error(&error))?;
    let thread_id = launched.thread_id.clone();
    if mode != "new_thread" {
        bind_thread(state, task, &thread_id).await;
    }
    Ok(thread_id)
}

/// `bindThread`: a one-thread task keeps the thread its first run launched.
async fn bind_thread(state: &SharedState, task: &Value, thread_id: &str) {
    let values = (
        thread_id.to_owned(),
        str_field(task, "id").unwrap_or_default().to_owned(),
        str_field(task, "createdAt").unwrap_or_default().to_owned(),
        str_field(task, "projectId").unwrap_or_default().to_owned(),
    );
    let _ = state
        .write(move |c| {
            let (thread, id, created, project) = values;
            c.execute(
                "UPDATE scheduled_tasks SET thread_id = ?1
                 WHERE task_id = ?2 AND created_at = ?3 AND project_id = ?4
                   AND thread_id IS NULL AND thread_mode != 'new_thread'",
                params![thread, id, created, project],
            )
        })
        .await;
    if matches!(
        crate::mcp::tools::access::shell(state, thread_id).await,
        Ok(None)
    ) {
        let _ = delete_for_thread(state, thread_id).await;
    }
}

/// Holds a task's run slot (`activeRuns`) until dropped.
struct RunSlot<'a> {
    state: &'a SharedState,
    id: String,
}

impl Drop for RunSlot<'_> {
    fn drop(&mut self) {
        locked(&service(self.state).active_runs).remove(&self.id);
    }
}

/// `runTask` for timed and manual runs.
async fn run_task(
    state: &SharedState,
    task: Value,
    trigger: Trigger,
    slot: Option<i64>,
) -> TaskResult<RunReport> {
    run_task_for(state, task, trigger, slot, None).await
}

/// `runTask`; `hook` is the delivery a webhook run answers.
async fn run_task_for(
    state: &SharedState,
    task: Value,
    trigger: Trigger,
    slot: Option<i64>,
    hook: Option<&mut webhook::WebhookRun<'_>>,
) -> TaskResult<RunReport> {
    let id = str_field(&task, "id").unwrap_or_default().to_owned();
    let started_at = now_ms();
    let started_iso = format_iso(started_at);
    let reserved = locked(&service(state).active_runs).insert(id.clone());
    if !reserved {
        if trigger != Trigger::Scheduled {
            return Err(TaskError::new(
                "Schedule task is already running.",
                Some(&id),
            ));
        }
        return Ok(RunReport {
            task,
            thread_id: None,
            dispatch_failed: false,
        });
    }
    let _slot = RunSlot {
        state,
        id: id.clone(),
    };
    let delivery = hook.as_ref().map(|hook| hook.delivery_id.to_owned());
    let result = run_reserved(state, &task, trigger, slot, started_at, &started_iso, hook).await;
    if let Err(error) = &result {
        release_stuck_run(state, &task, &started_iso, &error.message, delivery).await;
    }
    result
}

async fn run_reserved(
    state: &SharedState,
    task: &Value,
    trigger: Trigger,
    slot: Option<i64>,
    started_at: i64,
    started_iso: &str,
    mut hook: Option<&mut webhook::WebhookRun<'_>>,
) -> TaskResult<RunReport> {
    let id = str_field(task, "id").unwrap_or_default().to_owned();
    let unchanged = |active: Value| {
        Ok(RunReport {
            task: active,
            thread_id: None,
            dispatch_failed: false,
        })
    };
    let Some(active) = find(state, &id).await? else {
        if let Some(hook) = hook {
            return Err(hook.skip("The task was deleted before this delivery ran."));
        }
        if trigger != Trigger::Scheduled {
            return Err(TaskError::new("Schedule task not found.", Some(&id)));
        }
        return unchanged(task.clone());
    };
    if let Some(hook) = &hook {
        let delivery = hook.delivery_id.to_owned();
        let completed = read(
            state,
            "Could not load webhook delivery.",
            Some(&id),
            move |c| {
                c.query_row(
                    "SELECT EXISTS (SELECT 1 FROM scheduled_task_webhook_pending
                     WHERE delivery_id = ?1 AND state = 'completed')",
                    [delivery],
                    |row| row.get::<_, bool>(0),
                )
            },
        )
        .await?;
        if completed {
            return unchanged(active);
        }
    }
    if trigger == Trigger::Scheduled {
        let next = str_field(&active, "nextRunAt").and_then(parse_instant);
        if active["enabled"] != true
            || next.is_none_or(|next| next > started_at)
            || slot.is_some_and(|slot| slot > started_at)
        {
            return unchanged(active);
        }
    }
    let checks_queued_run = trigger == Trigger::Scheduled
        && active["schedule"]["type"] != "once"
        && !active["threadId"].is_null();
    if checks_queued_run
        && let Some(occurrence) = unfinished_occurrence(
            state,
            &id,
            str_field(&active, "threadId").unwrap_or_default(),
        )
        .await
    {
        reschedule_missed_run(
            state,
            &active,
            started_at,
            (occurrence == "held").then(|| HELD_OCCURRENCE_ERROR.to_owned()),
        )
        .await;
        return unchanged(active);
    }
    let gated = trigger == Trigger::Scheduled && active.get("gateScript").is_some();
    if gated {
        let script = str_field(&active, "gateScript")
            .unwrap_or_default()
            .to_owned();
        let gate = check_gate(state, &active, &script).await;
        if gate != Ok(true) {
            reschedule_missed_run(state, &active, now_ms(), gate.err()).await;
            return unchanged(active);
        }
    }
    if (checks_queued_run || gated)
        && find(state, &id).await?.map(|t| t["updatedAt"].clone())
            != Some(active["updatedAt"].clone())
    {
        return unchanged(active);
    }
    // Deliveries queued before a pause, a same-id recreation or a trigger change do not run.
    if let Some(hook) = hook.as_deref_mut() {
        let reason = if active["createdAt"] != task["createdAt"] {
            Some("The task was replaced before this delivery ran.".to_owned())
        } else if active["schedule"]["type"] != "webhook" {
            Some("The task's trigger changed before this delivery ran.".to_owned())
        } else if let Some(denial) = managed_policy::capability_denial("webhookTasks") {
            Some(denial)
        } else if active["enabled"] != true {
            Some("The task was paused before this delivery ran.".to_owned())
        } else {
            None
        };
        if let Some(reason) = reason {
            return Err(hook.skip(&reason));
        }
    }
    let delivery = hook.as_ref().map(|hook| hook.delivery_id.to_owned());
    let (key, at, marking) = (id.clone(), started_iso.to_owned(), delivery.clone());
    let marked = write(
        state,
        if delivery.is_some() {
            "Could not start webhook run."
        } else {
            "Could not mark schedule task as running."
        },
        Some(&id),
        move |c| {
            let marked = c.execute(
                "UPDATE scheduled_tasks SET updated_at = ?1, last_run_at = ?1,
               last_run_webhook_delivery_id = ?3, last_run_status = 'running',
               last_run_error = NULL, pending_outcome_thread_id = NULL,
               pending_outcome_message_id = NULL
             WHERE task_id = ?2",
                params![at, key, marking],
            )?;
            // Recovery tells this delivery from other windows waiting on the same task.
            if marked > 0
                && let Some(delivery) = marking
            {
                c.execute(
                    "UPDATE scheduled_task_webhook_pending SET state = 'running'
                     WHERE delivery_id = ?1",
                    [delivery],
                )?;
            }
            Ok(marked > 0)
        },
    )
    .await?;
    if !marked {
        return Err(TaskError::new("Schedule task not found.", Some(&id)));
    }
    service(state).notify_changed();
    let fire_key = match &delivery {
        Some(delivery) => format!("{id}:webhook:{delivery}"),
        None => format!("{id}:{started_at}:{}", trigger.as_str()),
    };
    let command_id = format!("scheduled-task:{fire_key}");
    let message_id = format!("scheduled-task-message:{fire_key}");
    let prompt = match &hook {
        Some(hook) => hook.prompt.to_owned(),
        None => str_field(&active, "prompt").unwrap_or_default().to_owned(),
    };
    let dispatched = dispatch_run(state, &active, &prompt, &command_id, &message_id).await;
    if let Some(hook) = hook.as_deref_mut() {
        hook.dispatched = dispatched.is_ok();
    }
    let completed_at = now_ms();
    let dispatch_failed = dispatched.is_err();
    let (status, error, thread_id) = match &dispatched {
        Ok(thread) => ("succeeded", None, Some(thread.clone())),
        Err(message) => ("failed", Some(message.clone()), None),
    };
    let values = (
        id.clone(),
        task.clone(),
        error,
        started_iso.to_owned(),
        thread_id.clone(),
        thread_id.as_ref().map(|_| message_id.clone()),
    );
    // One transaction, so an edit cannot land between reading the schedule and writing the next
    // run computed from it.
    let (recorded, written) = write(
        state,
        if delivery.is_some() {
            "Could not record webhook completion."
        } else {
            "Could not record schedule task run."
        },
        Some(&id),
        move |c| {
            let (id, task, error, started, thread, message) = values;
            let current = select_one(c, &id)?.map(|row| row.task);
            let source = current.clone().unwrap_or(task);
            let next = iso_opt(next_run_after_run(&source, Some(&started), completed_at));
            let mut completed = source.clone();
            completed["updatedAt"] = json!(format_iso(completed_at));
            completed["lastRunAt"] = json!(started);
            completed["nextRunAt"] = json!(next);
            completed["lastRunStatus"] = json!(status);
            completed["lastRunError"] = json!(error);
            completed["runCount"] = json!(source["runCount"].as_i64().unwrap_or(0) + 1);
            let Some(current) = current else {
                return Ok((completed, false));
            };
            // A window counts its run once, whichever attempt finishes its bookkeeping.
            if let Some(delivery) = delivery {
                let pending: Option<String> = c
                    .query_row(
                        "SELECT state FROM scheduled_task_webhook_pending WHERE delivery_id = ?1",
                        [&delivery],
                        |row| row.get(0),
                    )
                    .optional()?;
                if let Some(state) = pending {
                    if state == "completed" || state == "failed" {
                        return Ok((current, false));
                    }
                    c.execute(
                        "UPDATE scheduled_task_webhook_pending SET state = ?1 WHERE delivery_id = ?2",
                        params![if thread.is_some() { "completed" } else { "failed" }, delivery],
                    )?;
                }
            }
            let written = c.execute(
                "UPDATE scheduled_tasks SET updated_at = ?1, next_run_at = ?2,
               last_run_status = ?3, last_run_error = ?4, pending_outcome_thread_id = ?5,
               pending_outcome_message_id = ?6, run_count = run_count + 1
             WHERE task_id = ?7 AND last_run_status = 'running' AND last_run_at = ?8",
                params![format_iso(completed_at), next, status, error, thread, message, id, started],
            )? > 0;
            // A row recreated mid-run is not this run's, so report what is stored.
            Ok((if written { completed } else { current }, written))
        },
    )
    .await?;
    if written {
        service(state).notify_changed();
        if let Some(thread) = &thread_id {
            watch_run_outcome(
                state.clone(),
                id.clone(),
                started_iso.to_owned(),
                thread.clone(),
                message_id.clone(),
            );
        }
    }
    Ok(RunReport {
        task: recorded,
        thread_id,
        dispatch_failed,
    })
}

/// `releaseStuckRun`: a run that failed between its start and its record still ends.
async fn release_stuck_run(
    state: &SharedState,
    task: &Value,
    started_iso: &str,
    message: &str,
    delivery: Option<String>,
) {
    let id = str_field(task, "id").unwrap_or_default().to_owned();
    let reread = find(state, &id).await;
    if matches!(reread, Ok(None)) {
        return;
    }
    let source = reread.ok().flatten().unwrap_or_else(|| task.clone());
    let now = now_ms();
    let next = iso_opt(next_run_after_run(&source, Some(started_iso), now));
    let values = (id, message.to_owned(), next, format_iso(now), delivery);
    let _ = state
        .write(move |c| {
            let (id, message, next, now, delivery) = values;
            // A pending window's attempt counts only with its completion.
            c.execute(
                "UPDATE scheduled_tasks SET last_run_status = 'failed', last_run_error = ?1,
                   next_run_at = ?2, updated_at = ?3, run_count = run_count + CASE WHEN EXISTS (
                     SELECT 1 FROM scheduled_task_webhook_pending
                     WHERE delivery_id = ?5 AND state = 'running') THEN 0 ELSE 1 END
                 WHERE task_id = ?4 AND last_run_status = 'running'",
                params![message, next, now, id, delivery],
            )
        })
        .await;
    service(state).notify_changed();
}

fn unsuccessful_run_error(status: &str) -> &'static str {
    match status {
        "interrupted" => "The run was stopped.",
        "cancelled" => "The run was cancelled.",
        "rolled_back" => "The run was rolled back.",
        _ => "The run failed.",
    }
}

fn terminal(status: &str) -> bool {
    matches!(
        status,
        "completed" | "failed" | "cancelled" | "interrupted" | "rolled_back"
    )
}

/// `watchRunOutcome`: follows a dispatched run to its end in the background.
fn watch_run_outcome(
    state: SharedState,
    task_id: String,
    started_iso: String,
    thread_id: String,
    message_id: String,
) {
    tokio::spawn(async move {
        record_run_outcome(&state, &task_id, &started_iso, &thread_id, &message_id).await;
    });
}

/// The run a scheduled message started, followed through restarts and steers.
fn dispatched_run(
    c: &Connection,
    thread_id: &str,
    message_id: &str,
) -> rusqlite::Result<Option<Value>> {
    let runs = thread_runs(c, thread_id)?;
    let Some(first) = runs
        .iter()
        .filter(|run| run["userMessageId"] == message_id)
        .min_by_key(|run| run["ordinal"].as_i64().unwrap_or(0))
    else {
        return Ok(None);
    };
    let mut current = first.clone();
    for _ in 0..runs.len() {
        match runs
            .iter()
            .find(|candidate| candidate["restartContinuationOfRunId"] == current["id"])
        {
            Some(next) => current = next.clone(),
            None => break,
        }
    }
    Ok(Some(current))
}

fn thread_runs(c: &Connection, thread_id: &str) -> rusqlite::Result<Vec<Value>> {
    let mut statement = c.prepare(
        "SELECT payload_json FROM orchestration_v2_projection_runs WHERE thread_id = ?1",
    )?;
    statement
        .query_map([thread_id], |row| {
            crate::orchestration::parse_payload(&row.get::<_, String>(0)?)
        })?
        .collect()
}

fn message_run_id(c: &Connection, message_id: &str) -> rusqlite::Result<Option<String>> {
    c.query_row(
        "SELECT json_extract(payload_json, '$.runId') FROM orchestration_v2_projection_messages
         WHERE message_id = ?1",
        [message_id],
        |row| row.get(0),
    )
    .optional()
    .map(Option::flatten)
}

/// `latestRootProviderFailure`: the newest failed error item on a failed run's root node.
fn failed_error(c: &Connection, run: &Value) -> rusqlite::Result<Option<String>> {
    if run["status"] != "failed" {
        return Ok(None);
    }
    let mut statement = c.prepare(
        "SELECT payload_json FROM orchestration_v2_projection_turn_items
         WHERE json_extract(payload_json, '$.runId') = ?1 AND type = 'error'",
    )?;
    let items: Vec<Value> = statement
        .query_map([str_field(run, "id").unwrap_or_default()], |row| {
            crate::orchestration::parse_payload(&row.get::<_, String>(0)?)
        })?
        .collect::<rusqlite::Result<_>>()?;
    let latest = items
        .iter()
        .filter(|item| item["status"] == "failed" && item["nodeId"] == run["rootNodeId"])
        .max_by(|a, b| {
            let at = |item: &Value| str_field(item, "updatedAt").and_then(parse_instant);
            at(a)
                .cmp(&at(b))
                .then_with(|| a["ordinal"].as_i64().cmp(&b["ordinal"].as_i64()))
                .then_with(|| str_field(a, "id").cmp(&str_field(b, "id")))
        });
    Ok(latest.and_then(|item| str_field(&item["failure"], "message").map(str::to_owned)))
}

/// `recordRunOutcome`.
async fn record_run_outcome(
    state: &SharedState,
    task_id: &str,
    started_iso: &str,
    thread_id: &str,
    message_id: &str,
) {
    let finished = {
        let (task, message) = (task_id.to_owned(), message_id.to_owned());
        move |state: SharedState| async move {
            let _ = state
                .write(move |c| {
                    c.execute(
                        "UPDATE scheduled_tasks
                         SET pending_outcome_thread_id = NULL, pending_outcome_message_id = NULL
                         WHERE task_id = ?1 AND pending_outcome_message_id = ?2",
                        params![task, message],
                    )
                })
                .await;
        }
    };
    let mut published = state.orchestrator.engine.subscribe();
    let deadline = tokio::time::Instant::now() + RUN_OUTCOME_WAIT;
    let run = loop {
        let (thread, message) = (thread_id.to_owned(), message_id.to_owned());
        let read = state
            .read(move |c| {
                if crate::orchestration::shell::read_thread_shell(c, &thread)?.is_none() {
                    return Ok(Err(()));
                }
                Ok(Ok(dispatched_run(c, &thread, &message)?))
            })
            .await;
        match read {
            Err(_) => return,
            Ok(Err(()) | Ok(None)) => return finished(state.clone()).await,
            Ok(Ok(Some(run))) if terminal(run["status"].as_str().unwrap_or("")) => break run,
            Ok(Ok(Some(_))) => {}
        }
        let wait = tokio::time::timeout_at(deadline, async {
            loop {
                match published.recv().await {
                    Ok(event) => {
                        if matches!(&*event, crate::orchestration::engine::Published::Thread { thread_id: t, .. } if t == thread_id)
                        {
                            return true;
                        }
                    }
                    Err(broadcast::error::RecvError::Lagged(_)) => return true,
                    Err(broadcast::error::RecvError::Closed) => return false,
                }
            }
        })
        .await;
        if !matches!(wait, Ok(true)) {
            return;
        }
    };
    let status = run["status"].as_str().unwrap_or_default().to_owned();
    let (task, started) = (task_id.to_owned(), started_iso.to_owned());
    if status == "completed" {
        let changed = state
            .write(move |c| {
                let cleared = c.execute(
                    "UPDATE scheduled_tasks SET last_run_status = 'succeeded', last_run_error = NULL
                     WHERE task_id = ?1 AND last_run_at = ?2 AND last_run_status = 'failed'
                       AND last_run_error = ?3",
                    params![task, started, HELD_OCCURRENCE_ERROR],
                )?;
                let removed = c.execute(
                    "DELETE FROM scheduled_tasks
                     WHERE task_id = ?1 AND last_run_at = ?2 AND last_run_status = 'succeeded'
                       AND next_run_at IS NULL AND json_extract(schedule_json, '$.type') = 'once'
                       AND julianday(last_run_at) >= julianday(json_extract(schedule_json, '$.runAt'))",
                    params![task, started],
                )?;
                Ok(cleared + removed > 0)
            })
            .await
            .unwrap_or(false);
        if changed {
            service(state).notify_changed();
        }
        return finished(state.clone()).await;
    }
    let message = message_id.to_owned();
    let failed = run.clone();
    let read = state
        .read(move |c| Ok((message_run_id(c, &message)?, failed_error(c, &failed)?)))
        .await;
    let Ok((moved_to, provider_error)) = read else {
        return;
    };
    if status == "cancelled" && moved_to.as_deref() != str_field(&run, "id") {
        if moved_to.is_some() {
            let cleared = state
                .write(move |c| {
                    c.execute(
                        "UPDATE scheduled_tasks SET last_run_status = 'succeeded', last_run_error = NULL
                         WHERE task_id = ?1 AND last_run_at = ?2 AND last_run_status = 'failed'
                           AND last_run_error = ?3",
                        params![task, started, HELD_OCCURRENCE_ERROR],
                    )
                })
                .await
                .unwrap_or(0);
            if cleared > 0 {
                service(state).notify_changed();
            }
        }
        return finished(state.clone()).await;
    }
    let error = provider_error.unwrap_or_else(|| unsuccessful_run_error(&status).to_owned());
    let updated = state
        .write(move |c| {
            c.execute(
                "UPDATE scheduled_tasks SET last_run_status = 'failed', last_run_error = ?1
                 WHERE task_id = ?2 AND last_run_at = ?3
                   AND (last_run_status = 'succeeded'
                     OR (last_run_status = 'failed' AND last_run_error = ?4))",
                params![error, task, started, HELD_OCCURRENCE_ERROR],
            )
        })
        .await
        .unwrap_or(0);
    if updated > 0 {
        service(state).notify_changed();
    }
    finished(state.clone()).await;
}

/// `runDueTasks`: fires every enabled task whose next run has come.
async fn run_due_tasks(state: &SharedState) {
    let now = now_ms();
    let version = {
        let due = locked(&service(state).due);
        if due
            .hint
            .is_some_and(|(due_at, checked)| due_at > now && now - checked < DUE_HINT_MAX_AGE_MS)
        {
            return;
        }
        due.version
    };
    let now_iso = format_iso(now);
    let Ok(next) = state
        .read(|c| {
            c.query_row(
                "SELECT MIN(next_run_at) FROM scheduled_tasks
                 WHERE enabled = 1 AND next_run_at IS NOT NULL AND last_run_status <> 'running'",
                [],
                |row| row.get::<_, Option<String>>(0),
            )
        })
        .await
    else {
        return;
    };
    if next.as_ref().is_none_or(|next| *next > now_iso) {
        let due_at = match &next {
            None => Some(i64::MAX),
            Some(next) => parse_instant(next),
        };
        if let Some(due_at) = due_at.filter(|at| *at > now) {
            let mut due = locked(&service(state).due);
            if due.version == version {
                due.hint = Some((due_at, now));
            }
        }
        return;
    }
    let iso = now_iso.clone();
    let Ok(rows) = state
        .read(move |c| {
            let mut statement = c.prepare(&format!(
                "SELECT {COLUMNS} FROM scheduled_tasks
                 WHERE enabled = 1 AND next_run_at IS NOT NULL AND next_run_at <= ?1
                   AND last_run_status <> 'running'
                 ORDER BY next_run_at ASC, task_id ASC"
            ))?;
            statement
                .query_map([iso], read_row)?
                .collect::<rusqlite::Result<Vec<_>>>()
        })
        .await
    else {
        return;
    };
    for row in rows.into_iter().flatten() {
        let task = row.task;
        let Some(due_at) = str_field(&task, "nextRunAt").and_then(parse_instant) else {
            continue;
        };
        let state = state.clone();
        tokio::spawn(async move {
            let slot = if is_missed_fixed_time_run(&task["schedule"], due_at, now) {
                current_fixed_time_slot(&task["schedule"], now)
            } else {
                Some(due_at)
            };
            match slot {
                None => {
                    reschedule_missed_run(
                        &state,
                        &task,
                        now,
                        Some(
                            "Missed a scheduled run because the server was not running at that time."
                                .into(),
                        ),
                    )
                    .await;
                }
                Some(slot) => {
                    let _ = run_task(&state, task, Trigger::Scheduled, Some(slot)).await;
                }
            }
        });
    }
}

/// Startup: resets runs a restart left marked running, resumes outcome watches.
async fn recover(state: &SharedState) {
    let Ok(rows) = state.read(select_all).await else {
        return;
    };
    let now = now_ms();
    let stuck: Vec<Value> = rows
        .into_iter()
        .map(|row| row.task)
        .filter(|task| task["lastRunStatus"] == "running")
        .collect();
    for task in &stuck {
        let enabled = task["enabled"] == true;
        let schedule = &task["schedule"];
        let slot = if enabled {
            current_fixed_time_slot(schedule, now)
        } else {
            None
        };
        let started = str_field(task, "lastRunAt").and_then(parse_instant);
        let scheduled_next = str_field(task, "nextRunAt").and_then(parse_instant);
        let next = match (slot, started) {
            (Some(slot), Some(started)) if started < slot => Some(format_iso(slot)),
            _ => iso_opt(next_run_after_run(task, str_field(task, "lastRunAt"), now)),
        };
        let retry_at = if next.is_none() && enabled && schedule["type"] == "once" {
            str_field(schedule, "runAt").and_then(parse_instant)
        } else {
            match (slot, started, scheduled_next) {
                (Some(slot), Some(started), Some(scheduled))
                    if started >= slot && scheduled <= slot =>
                {
                    Some(slot)
                }
                _ => None,
            }
        };
        let id = str_field(task, "id").unwrap_or_default().to_owned();
        let retry = match (retry_at, started) {
            (Some(_), Some(started)) => {
                let commands: Vec<String> = ["scheduled", "manual"]
                    .iter()
                    .map(|trigger| format!("scheduled-task:{id}:{started}:{trigger}"))
                    .collect();
                state
                    .read(move |c| {
                        let found: bool = c.query_row(
                            "SELECT EXISTS (SELECT 1 FROM orchestration_command_receipts
                             WHERE status = 'accepted' AND command_id IN (?1, ?2))",
                            params![commands[0], commands[1]],
                            |row| row.get(0),
                        )?;
                        Ok(!found)
                    })
                    .await
                    .unwrap_or(false)
            }
            _ => false,
        };
        let next_value = if retry {
            retry_at.map(format_iso)
        } else {
            next
        };
        let values = (id, next_value, format_iso(now), retry);
        let _ = state
            .write(move |c| {
                let (id, next, now, retry) = values;
                c.execute(
                    "UPDATE scheduled_tasks SET last_run_status = 'failed', last_run_error = ?1,
                       next_run_at = ?2, updated_at = ?3,
                       run_count = run_count + CASE WHEN ?4 = 1 THEN 0 WHEN EXISTS (
                         SELECT 1 FROM scheduled_task_webhook_pending
                         WHERE task_id IS ?5 AND state = 'running'
                           AND delivery_id = scheduled_tasks.last_run_webhook_delivery_id
                       ) THEN 0 ELSE 1 END
                     WHERE task_id IS ?5 AND last_run_status = 'running'",
                    params![RESTART_INTERRUPTED, next, now, i64::from(retry), id],
                )
            })
            .await;
    }
    if !stuck.is_empty() {
        service(state).notify_changed();
    }
    let Ok(pending) = state
        .read(|c| {
            let mut statement = c.prepare(
                "SELECT task_id, last_run_at, pending_outcome_thread_id, pending_outcome_message_id
                 FROM scheduled_tasks
                 WHERE pending_outcome_message_id IS NOT NULL AND last_run_at IS NOT NULL",
            )?;
            statement
                .query_map([], |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                        row.get::<_, String>(3)?,
                    ))
                })?
                .collect::<rusqlite::Result<Vec<_>>>()
        })
        .await
    else {
        return;
    };
    for (task, started, thread, message) in pending {
        watch_run_outcome(state.clone(), task, started, thread, message);
    }
}

/// Starts the scheduler: startup recovery, then a due check now and every five seconds.
pub fn start(state: &SharedState) {
    let state = state.clone();
    tokio::spawn(async move {
        recover(&state).await;
        let mut tick = tokio::time::interval(TICK);
        loop {
            tick.tick().await;
            run_due_tasks(&state).await;
            webhook::dispatch_pending(&state).await;
        }
    });
}
