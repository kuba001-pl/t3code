//! Agent feedback (`FeedbackService`, `FeedbackStore`, `FeedbackReport`). Reports are stored in
//! `agent_feedback`; a requested one is shown in a card first. This server has no analytics
//! pipeline, so delivery always reads as refused, as Node's does with telemetry off: stored
//! reports are marked not sent and an approved card settles as cancelled.

pub mod scrub;
pub mod trace;

use std::collections::{HashMap, VecDeque};
use std::sync::{LazyLock, Mutex};

use rusqlite::OptionalExtension as _;
use serde_json::{Map, Value, json};

use crate::SharedState;
use crate::orchestration::str_field;

pub const CLI_CLIENT_LABEL: &str = "t3 feedback cli";
const CARD_PREFIX: &str = "turn-item:feedback-request:";
const MAX_REPORTS_PER_TURN: i64 = 3;
const MAX_REPORTS_OUTSIDE_TURNS_PER_HOUR: i64 = 10;
const REPEAT_REPORT_WINDOW_HOURS: i64 = 24;
const TOOL_FAILURE_REPORT_WINDOW_MS: i64 = 10 * 60_000;
const MAX_FAILURE_THREADS: usize = 256;
const AWAITING_APPROVAL_NOTE: &str = "The user sees this report in a card and chooses there whether to send it and whether to include the conversation. Nothing is sent until they do, and you will not learn their choice. Do not wait for it or send it another way. Call again only if the user asks to change it; that shows a new card.";

/// Listed `t3` command paths a report may name.
const T3_CLI_COMMANDS: &[&str] = &[
    "t3",
    "t3 help",
    "t3 serve",
    "t3 app",
    "t3 pair",
    "t3 auth",
    "t3 auth connect-device",
    "t3 auth connect-device approve",
    "t3 auth connect-device list",
    "t3 auth connect-device revoke",
    "t3 auth pairing",
    "t3 auth pairing create",
    "t3 auth pairing list",
    "t3 auth pairing revoke",
    "t3 auth session",
    "t3 auth session issue",
    "t3 auth session list",
    "t3 auth session revoke",
    "t3 environment",
    "t3 environment name",
    "t3 environment link",
    "t3 environment list",
    "t3 environment unlink",
    "t3 browser",
    "t3 browser setup",
    "t3 project",
    "t3 project add",
    "t3 project remove",
    "t3 project rename",
    "t3 thread",
    "t3 thread list",
    "t3 thread start",
    "t3 thread send",
    "t3 thread show",
    "t3 thread configure",
    "t3 feedback",
    "t3 feedback list",
    "t3 workflow",
    "t3 workflow start",
    "t3 workflow list",
    "t3 workflow show",
    "t3 workflow resume",
    "t3 workflow cancel",
    "t3 workflow signal",
    "t3 workflow withdraw",
    "t3 workflow questions",
    "t3 workflow hooks",
    "t3 workflow store",
    "t3 workflow store list",
    "t3 workflow store set",
    "t3 workflow store delete",
    "t3 up",
    "t3 status",
    "t3 service",
    "t3 service install",
    "t3 service restart",
    "t3 service uninstall",
    "t3 service status",
    "t3 service protect",
    "t3 update",
    "t3 install",
    "t3 uninstall",
    "t3 theme",
    "t3 theme set",
    "t3 theme clear",
    "t3 theme show",
    "t3 trace",
    "t3 trace summary",
    "t3 doctor",
    "t3 policy",
    "t3 policy show",
    "t3 policy check",
    "t3 policy templates",
    "t3 policy settings",
    "t3 triage",
    "t3 connect",
    "t3 connect link",
    "t3 connect login",
    "t3 connect logout",
    "t3 connect publish",
    "t3 connect request",
    "t3 connect request status",
    "t3 connect request cancel",
    "t3 connect status",
    "t3 connect unlink",
];

/// Why a report was not stored or shown.
pub enum Refused {
    Off,
    NotRequested { cli: bool },
    Approval,
    Limit(&'static str),
    Storage,
}

impl Refused {
    pub fn message(&self) -> String {
        match self {
            Self::Off => "Agent feedback is off. Turn it on in T3 Code under Settings > Labs, then try again.".into(),
            Self::NotRequested { cli: true } => "Agent feedback is set to When I ask: ask your agent in a thread to send it, so you can approve what is sent.".into(),
            Self::NotRequested { cli: false } => "Agent feedback is set to When I ask: send a report only when the user asks for one.".into(),
            Self::Approval => "A report the user asks for is shown to them for approval in their thread, and this call has no active thread turn, so nothing was sent.".into(),
            Self::Limit("turn") => format!("This turn already sent {MAX_REPORTS_PER_TURN} agent feedback reports; nothing was sent."),
            Self::Limit("cards") => format!("This turn already showed the user {MAX_REPORTS_PER_TURN} agent feedback reports to approve; nothing was shown."),
            Self::Limit(_) => format!("This machine already sent {MAX_REPORTS_OUTSIDE_TURNS_PER_HOUR} agent feedback reports outside a turn in the last hour; nothing was sent."),
            Self::Storage => "Could not save agent feedback.".into(),
        }
    }

    pub fn code(&self) -> &'static str {
        if matches!(self, Self::Storage) {
            "orchestration_error"
        } else {
            "invalid_request"
        }
    }
}

fn storage<E>(_: E) -> Refused {
    Refused::Storage
}

/// `allowedBy`: nothing while Off, and only approved reports while When I ask.
pub fn allowed_by(mode: &str, user_requested: bool, cli: bool) -> Result<(), Refused> {
    match mode {
        "off" => Err(Refused::Off),
        "on-request" if !user_requested => Err(Refused::NotRequested { cli }),
        _ => Ok(()),
    }
}

fn mode(state: &SharedState) -> String {
    state.host.settings.get()["agentFeedback"]["mode"]
        .as_str()
        .unwrap_or("on-request")
        .to_owned()
}

fn tool_names() -> Vec<&'static str> {
    crate::mcp::catalog::CATALOG
        .iter()
        .map(|tool| tool.name.as_str())
        .collect()
}

static T3_PREFIX: LazyLock<regex::Regex> = LazyLock::new(|| {
    regex::Regex::new(r"(?i)^(?:mcp[-_]{1,2})?t3[-_]?code(?:[-_]direct)?(?:_{1,2}|[.:/])")
        .expect("valid regex")
});

/// `resolveT3ToolName`: the bare name of a registered T3 tool however a provider prefixed it.
pub fn resolve_t3_tool_name(name: &str, tool_names: &[&str]) -> Option<String> {
    let tool = crate::orchestration::mcp_tools::resolve_t3_tool_among(Some(name), tool_names)
        .map_or_else(|| T3_PREFIX.replace(name, "").into_owned(), str::to_owned);
    if tool_names.contains(&tool.as_str()) {
        return Some(tool);
    }
    // OpenCode 2 prefixes tools with `t3-code-<thread>_`: the longest name wins.
    if !name.to_lowercase().starts_with("t3-code-") {
        return None;
    }
    tool_names
        .iter()
        .filter(|candidate| name.ends_with(&format!("_{candidate}")))
        .max_by_key(|candidate| candidate.len())
        .map(|candidate| (*candidate).to_owned())
}

/// `resolveFeedbackSubject`: a T3 tool, a `t3` command, or `general`.
fn resolve_subject(value: &str, tool_names: &[&str]) -> String {
    let subject = value.trim();
    if T3_CLI_COMMANDS.contains(&subject) {
        return subject.to_owned();
    }
    resolve_t3_tool_name(subject, tool_names).unwrap_or_else(|| "general".into())
}

/// `ToolFailures`: each thread's latest failed call per tool, kept for a report about it.
type Failures = (
    HashMap<String, HashMap<String, (String, i64)>>,
    VecDeque<String>,
);
static FAILURES: LazyLock<Mutex<Failures>> = LazyLock::new(Mutex::default);

pub fn note_failure(thread_id: &str, tool: &str, code: &str) {
    let mut guard = FAILURES.lock().expect("tool failures");
    let (by_thread, order) = &mut *guard;
    order.retain(|id| id != thread_id);
    order.push_back(thread_id.to_owned());
    by_thread
        .entry(thread_id.to_owned())
        .or_default()
        .insert(tool.to_owned(), (code.to_owned(), crate::time::now_ms()));
    if order.len() > MAX_FAILURE_THREADS
        && let Some(oldest) = order.pop_front()
    {
        by_thread.remove(&oldest);
    }
}

fn latest_failure(thread_id: &str, tool: &str) -> Option<String> {
    let guard = FAILURES.lock().expect("tool failures");
    let (code, at) = guard.0.get(thread_id)?.get(tool)?;
    (crate::time::now_ms() - at <= TOOL_FAILURE_REPORT_WINDOW_MS).then(|| code.clone())
}

/// Serializes limit checks with their writes (`FeedbackStore.lock`).
static LOCK: LazyLock<tokio::sync::Mutex<()>> = LazyLock::new(Default::default);
/// Serializes answers from their claim through settling their card.
static ANSWERING: LazyLock<tokio::sync::Mutex<()>> = LazyLock::new(Default::default);

pub fn username() -> Option<String> {
    use std::os::unix::fs::MetadataExt as _;
    let uid = std::fs::metadata("/proc/self").ok()?.uid().to_string();
    std::fs::read_to_string("/etc/passwd")
        .ok()?
        .lines()
        .map(|line| line.split(':').collect::<Vec<_>>())
        .find(|fields| fields.get(2) == Some(&uid.as_str()))
        .and_then(|fields| fields.first().map(|name| (*name).to_owned()))
}

struct Context {
    thread: Option<Value>,
    runs: Vec<Value>,
    project: Option<(String, String)>,
}

async fn context(state: &SharedState, thread_id: Option<&str>) -> Result<Context, Refused> {
    let Some(thread_id) = thread_id.map(str::to_owned) else {
        return Ok(Context {
            thread: None,
            runs: Vec::new(),
            project: None,
        });
    };
    state
        .read(move |connection| {
            let thread: Option<String> = connection
                .query_row(
                    "SELECT payload_json FROM orchestration_v2_projection_threads WHERE thread_id = ?1",
                    [&thread_id],
                    |row| row.get(0),
                )
                .optional()?;
            let thread: Option<Value> = thread.and_then(|text| serde_json::from_str(&text).ok());
            let runs = match &thread {
                Some(_) => crate::orchestration::mutations::runs(connection, &thread_id)
                    .unwrap_or_default(),
                None => Vec::new(),
            };
            let project = match thread.as_ref().and_then(|t| str_field(t, "projectId")) {
                Some(project_id) => connection
                    .query_row(
                        "SELECT workspace_root, title FROM projection_projects WHERE project_id = ?1",
                        [project_id],
                        |row| Ok((row.get(0)?, row.get(1)?)),
                    )
                    .optional()?,
                None => None,
            };
            Ok(Context {
                thread,
                runs,
                project,
            })
        })
        .await
        .map_err(storage)
}

async fn sensitive(thread_id: Option<&str>, context: &Context) -> Vec<String> {
    let field = |key: &str| {
        context
            .thread
            .as_ref()
            .and_then(|thread| str_field(thread, key))
            .unwrap_or_default()
            .to_owned()
    };
    let (root, title) = context.project.clone().unwrap_or_default();
    let identity = match context.project.as_ref() {
        Some((root, _)) => crate::forge::identity::resolve(root).await,
        None => None,
    }
    .unwrap_or(Value::Null);
    let text = |value: &Value| value.as_str().unwrap_or_default().to_owned();
    let owner_name = match (identity["owner"].as_str(), identity["name"].as_str()) {
        (Some(owner), Some(name)) => format!("{owner}/{name}"),
        _ => String::new(),
    };
    vec![
        thread_id.unwrap_or_default().to_owned(),
        field("projectId"),
        std::env::var("HOME").unwrap_or_default(),
        username().unwrap_or_default(),
        crate::environment::hostname().unwrap_or_default(),
        field("worktreePath"),
        field("branch"),
        root,
        title,
        text(&identity["locator"]["remoteUrl"]),
        text(&identity["origin"]["remoteUrl"]),
        text(&identity["webUrl"]),
        text(&identity["canonicalKey"]),
        owner_name,
    ]
}

/// `FeedbackService.submit`: an unprompted report is stored at once; a requested one shows its
/// card and waits for the user.
pub async fn submit(
    state: &SharedState,
    input: &Value,
    cli: bool,
    thread_id: Option<&str>,
) -> Result<Value, Refused> {
    let user_requested = input["userRequested"] == true;
    // Early, so a refused report shows no card; storing applies the rule again under the lock.
    allowed_by(&mode(state), user_requested, cli)?;
    let names = tool_names();
    let subject = resolve_subject(str_field(input, "subject").unwrap_or_default(), &names);
    if user_requested && thread_id.is_none() {
        return Err(Refused::Approval);
    }
    let context = context(state, thread_id).await?;
    let sensitive = sensitive(thread_id, &context).await;
    let text = |key: &str| {
        json!(scrub::scrub(
            str_field(input, key).unwrap_or_default(),
            &sensitive
        ))
    };
    let mut preview = Map::new();
    preview.insert("kind".into(), input["kind"].clone());
    preview.insert("subject".into(), json!(subject));
    preview.insert("expected".into(), text("expected"));
    preview.insert("actual".into(), text("actual"));
    preview.insert("workaround".into(), text("workaround"));
    let id = uuid::Uuid::now_v7().to_string();
    let active = context
        .thread
        .as_ref()
        .and_then(|_| {
            context
                .runs
                .iter()
                .filter(|run| crate::orchestration::mutations::is_active_run(run))
                .max_by_key(|run| run["ordinal"].as_i64().unwrap_or_default())
        })
        .cloned();
    let run_id = active
        .as_ref()
        .and_then(|run| str_field(run, "id"))
        .map(str::to_owned);
    if !user_requested {
        let error_code = thread_id.and_then(|thread| latest_failure(thread, &subject));
        preview.insert("trace".into(), Value::Null);
        return store(
            state,
            preview,
            &id,
            if cli { "cli" } else { "mcp" },
            thread_id,
            run_id.as_deref(),
            error_code.as_deref(),
        )
        .await;
    }
    let thread_id = thread_id.unwrap_or_default();
    let Some(run) = active.filter(|run| !run["rootNodeId"].is_null()) else {
        return Err(Refused::Approval);
    };
    let turns = input["turns"].as_i64().unwrap_or(1);
    let run_ids: Vec<String> = context
        .runs
        .iter()
        .filter_map(|run| str_field(run, "id").map(str::to_owned))
        .collect();
    let lookup = thread_id.to_owned();
    let items = state
        .read(move |connection| trace_items(connection, &lookup, &run_ids))
        .await
        .map_err(storage)?;
    let settings = state.host.settings.get();
    let driver_of = |run: &Value| {
        crate::orchestration::commands::instance_driver(
            &settings,
            str_field(run, "providerInstanceId").unwrap_or_default(),
        )
    };
    let submitting = str_field(&run, "id").unwrap_or_default();
    let build = |with_text: bool| {
        trace::build(&trace::TraceInput {
            runs: &context.runs,
            items: &items,
            turns,
            with_text,
            sensitive: &sensitive,
            t3_tools: &names,
            driver_of: &driver_of,
            submitting_run_id: submitting,
        })
    };
    let outline = build(false);
    let conversation = build(true);
    preview.insert("trace".into(), outline);
    let _guard = LOCK.lock().await;
    let (shown_thread, shown_run) = (thread_id.to_owned(), submitting.to_owned());
    let shown: i64 = state
        .read(move |connection| {
            connection.query_row(
                "SELECT COUNT(*) FROM orchestration_v2_projection_turn_items
                 WHERE thread_id = ?1 AND run_id = ?2 AND type = 'feedback_request'",
                [&shown_thread, &shown_run],
                |row| row.get(0),
            )
        })
        .await
        .map_err(storage)?;
    if shown >= MAX_REPORTS_PER_TURN {
        return Err(Refused::Limit("cards"));
    }
    let conversation =
        (conversation["textTurns"].as_i64().unwrap_or(0) > 0).then_some(conversation);
    record(
        state,
        &id,
        thread_id,
        &run,
        &run["rootNodeId"],
        Value::Object(preview),
        "pending",
        conversation,
    )
    .await
    .map_err(storage)?;
    Ok(json!({"status": "awaiting_approval", "note": AWAITING_APPROVAL_NOTE}))
}

fn trace_items(
    connection: &rusqlite::Connection,
    thread_id: &str,
    run_ids: &[String],
) -> rusqlite::Result<Vec<Value>> {
    let mut statement = connection.prepare(
        "SELECT run_id, type, payload_json FROM orchestration_v2_projection_turn_items
         WHERE thread_id = ?1 ORDER BY ordinal, turn_item_id",
    )?;
    let rows = statement.query_map([thread_id], |row| {
        Ok((
            row.get::<_, Option<String>>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, String>(2)?,
        ))
    })?;
    let mut items = Vec::new();
    for row in rows {
        let (run_id, kind, payload) = row?;
        if run_id.is_some_and(|run| run_ids.contains(&run))
            && trace::ITEM_TYPES.contains(&kind.as_str())
            && let Ok(item) = serde_json::from_str(&payload)
        {
            items.push(item);
        }
    }
    Ok(items)
}

/// Dispatches `feedback_request.record` for a card.
#[allow(clippy::too_many_arguments)]
async fn record(
    state: &SharedState,
    report_id: &str,
    thread_id: &str,
    run: &Value,
    node_id: &Value,
    preview: Value,
    status: &str,
    conversation: Option<Value>,
) -> Result<(), String> {
    let mut command = json!({
        "type": "feedback_request.record",
        "commandId": format!("feedback-request:{report_id}:{status}"),
        "threadId": thread_id,
        "runId": run["id"],
        "nodeId": node_id,
        "turnItemId": format!("{CARD_PREFIX}{report_id}"),
        "preview": preview,
    });
    if let Some(conversation) = conversation {
        command["conversationTrace"] = conversation;
    }
    command["feedbackStatus"] = json!(status);
    Box::pin(state.orchestrator.dispatch_server_json(command))
        .await
        .map(|_| ())
        .map_err(|error| error.to_string())
}

/// `FeedbackStore.insert`: stores a report under the mode rule (and, unprompted, its limits);
/// answers whether it would be sent.
async fn insert(
    state: &SharedState,
    report: &Map<String, Value>,
    run_id: Option<&str>,
    error_code: Option<&str>,
) -> Result<bool, Refused> {
    let mode = mode(state);
    let report = report.clone();
    let run_id = run_id.map(str::to_owned);
    let error_code = error_code.map(str::to_owned);
    let user_requested = report["userRequested"] == true;
    let write = state.write(move |connection| {
        let cli = report["source"] == "cli";
        if !user_requested {
            let limited = match &run_id {
                Some(run) => {
                    let count: i64 = connection.query_row(
                        "SELECT COUNT(*) FROM agent_feedback WHERE run_id = ?1 AND user_requested = 0",
                        [run],
                        |row| row.get(0),
                    )?;
                    (count >= MAX_REPORTS_PER_TURN).then_some("turn")
                }
                None => {
                    let since = crate::time::format_iso(crate::time::now_ms() - 3_600_000);
                    let count: i64 = connection.query_row(
                        "SELECT COUNT(*) FROM agent_feedback WHERE run_id IS NULL AND created_at > ?1",
                        [&since],
                        |row| row.get(0),
                    )?;
                    (count >= MAX_REPORTS_OUTSIDE_TURNS_PER_HOUR).then_some("hour")
                }
            };
            if let Some(scope) = limited {
                return Ok(Err(Refused::Limit(scope)));
            }
        }
        if let Err(refused) = allowed_by(&mode, user_requested, cli) {
            return Ok(Err(refused));
        }
        let subject = report["subject"].as_str().unwrap_or_default();
        let send = user_requested || {
            let since = crate::time::format_iso(
                crate::time::now_ms() - REPEAT_REPORT_WINDOW_HOURS * 3_600_000,
            );
            connection
                .query_row(
                    "SELECT 1 FROM agent_feedback
                     WHERE subject = ?1 AND error_code IS ?2
                       AND user_requested = 0 AND sent = 1 AND created_at > ?3
                     LIMIT 1",
                    rusqlite::params![subject, error_code, since],
                    |_| Ok(()),
                )
                .optional()?
                .is_none()
        };
        let text = |key: &str| report[key].as_str().unwrap_or_default().to_owned();
        let trace = (!report["trace"].is_null()).then(|| report["trace"].to_string());
        connection.execute(
            "INSERT INTO agent_feedback (id, thread_id, run_id, created_at, kind, subject,
               expected, actual, workaround, user_requested, trace, source, error_code, sent)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)",
            rusqlite::params![
                text("id"),
                report["threadId"].as_str(),
                run_id,
                text("createdAt"),
                text("kind"),
                subject,
                text("expected"),
                text("actual"),
                text("workaround"),
                i64::from(user_requested),
                trace,
                text("source"),
                error_code,
                i64::from(send),
            ],
        )?;
        Ok(Ok(send))
    });
    if user_requested {
        write.await.map_err(storage)?
    } else {
        let _guard = LOCK.lock().await;
        write.await.map_err(storage)?
    }
}

/// `FeedbackStore.deliver`: there is no analytics pipeline here, so the report stays local.
async fn deliver(state: &SharedState, id: &str) -> Result<bool, Refused> {
    let id = id.to_owned();
    state
        .write(move |connection| {
            connection.execute("UPDATE agent_feedback SET sent = 0 WHERE id = ?1", [&id])
        })
        .await
        .map_err(storage)?;
    Ok(false)
}

async fn store(
    state: &SharedState,
    preview: Map<String, Value>,
    id: &str,
    source: &str,
    thread_id: Option<&str>,
    run_id: Option<&str>,
    error_code: Option<&str>,
) -> Result<Value, Refused> {
    let mut report = preview;
    report.insert("userRequested".into(), json!(false));
    report.insert("source".into(), json!(source));
    report.insert("id".into(), json!(id));
    report.insert("threadId".into(), json!(thread_id));
    report.insert("createdAt".into(), json!(crate::time::now_iso()));
    let send = insert(state, &report, run_id, error_code).await?;
    let sent = send && deliver(state, id).await?;
    // `FeedbackSubmitResult` field order.
    let mut result = Map::new();
    for key in [
        "kind",
        "subject",
        "expected",
        "actual",
        "workaround",
        "userRequested",
        "id",
        "threadId",
        "createdAt",
        "source",
    ] {
        result.insert(key.into(), report[key].clone());
    }
    result.insert("sent".into(), json!(sent));
    result.insert("trace".into(), Value::Null);
    Ok(Value::Object(result))
}

/// `AgentFeedbackRequestError` reasons.
pub enum AnswerError {
    LoadFailed(Option<Value>),
    NotFound,
    AlreadyAnswered,
    FeedbackOff,
    RecordFailed,
}

/// `FeedbackStore.answer`: Send stores and sends what the card shows; either answer closes it.
pub async fn answer(state: &SharedState, input: &Value) -> Result<(), AnswerError> {
    let thread_id = str_field(input, "threadId").unwrap_or_default().to_owned();
    let item_id = str_field(input, "turnItemId")
        .unwrap_or_default()
        .to_owned();
    let (lookup_thread, lookup_item) = (thread_id.clone(), item_id.clone());
    let loaded = state
        .read(move |connection| {
            let exists = connection
                .query_row(
                    "SELECT 1 FROM orchestration_v2_projection_threads WHERE thread_id = ?1",
                    [&lookup_thread],
                    |_| Ok(()),
                )
                .optional()?;
            if exists.is_none() {
                return Ok(None);
            }
            let item: Option<String> = connection
                .query_row(
                    "SELECT payload_json FROM orchestration_v2_projection_turn_items
                     WHERE thread_id = ?1 AND turn_item_id = ?2 AND type = 'feedback_request'",
                    [&lookup_thread, &lookup_item],
                    |row| row.get(0),
                )
                .optional()?;
            let runs = crate::orchestration::mutations::runs(connection, &lookup_thread)
                .unwrap_or_default();
            Ok(Some((
                item.and_then(|text| serde_json::from_str::<Value>(&text).ok()),
                runs,
            )))
        })
        .await
        .map_err(|_| AnswerError::LoadFailed(None))?;
    let Some((item, runs)) = loaded else {
        return Err(AnswerError::LoadFailed(Some(json!({
            "name": "OrchestratorProjectionError",
            "message": format!("Failed to load orchestration projection for thread {thread_id}."),
            "cause": {
                "name": "ProjectionStoreThreadNotFoundError",
                "message": format!("No orchestration projection exists for thread {thread_id}."),
            },
        }))));
    };
    let Some(item) = item.filter(|item| {
        item["threadId"] == thread_id.as_str()
            && !item["runId"].is_null()
            && !item["nodeId"].is_null()
            && item_id.starts_with(CARD_PREFIX)
    }) else {
        return Err(AnswerError::NotFound);
    };
    if item["feedbackStatus"] != "pending" {
        return Err(AnswerError::AlreadyAnswered);
    }
    let report_id = &item_id[CARD_PREFIX.len()..];
    let run = runs
        .iter()
        .find(|run| run["id"] == item["runId"])
        .cloned()
        .unwrap_or_else(|| json!({"id": item["runId"]}));
    let settle = |status: &'static str, trace: Value| {
        let mut preview = item["preview"].clone();
        preview["trace"] = trace;
        let (state, run, node, thread) = (
            state.clone(),
            run.clone(),
            item["nodeId"].clone(),
            thread_id.clone(),
        );
        let report_id = report_id.to_owned();
        async move {
            record(
                &state, &report_id, &thread, &run, &node, preview, status, None,
            )
            .await
            .map_err(|_| AnswerError::RecordFailed)
        }
    };
    let _guard = ANSWERING.lock().await;
    let (claim_item, claim_report) = (item_id.clone(), report_id.to_owned());
    let claimed = state
        .read(move |connection| {
            let waiting = connection
                .query_row(
                    "SELECT 1 FROM orchestration_v2_projection_turn_items
                     WHERE turn_item_id = ?1 AND status = 'waiting'",
                    [&claim_item],
                    |_| Ok(()),
                )
                .optional()?;
            let stored: Option<(i64, Option<String>)> = connection
                .query_row(
                    "SELECT sent, trace FROM agent_feedback WHERE id = ?1",
                    [&claim_report],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .optional()?;
            Ok((waiting.is_some(), stored))
        })
        .await
        .map_err(|_| AnswerError::RecordFailed)?;
    let (waiting, stored) = claimed;
    if !waiting {
        return Err(AnswerError::AlreadyAnswered);
    }
    // Stored before its card settled (a crash or a failed record): settle it now.
    if let Some((sent, trace)) = stored {
        if sent != 1 {
            return settle("cancelled", item["preview"]["trace"].clone()).await;
        }
        let trace = trace
            .and_then(|text| serde_json::from_str(&text).ok())
            .unwrap_or(Value::Null);
        return settle("sent", trace).await;
    }
    if input["answer"] == "decline" {
        return settle("declined", item["preview"]["trace"].clone()).await;
    }
    let trace = if input["includeConversation"] == true && item.get("conversationTrace").is_some() {
        item["conversationTrace"].clone()
    } else {
        item["preview"]["trace"].clone()
    };
    let mut report = Map::new();
    for key in ["kind", "subject", "expected", "actual", "workaround"] {
        report.insert(key.into(), item["preview"][key].clone());
    }
    report.insert("trace".into(), trace.clone());
    report.insert("userRequested".into(), json!(true));
    report.insert("source".into(), json!("mcp"));
    report.insert("id".into(), json!(report_id));
    report.insert("threadId".into(), json!(thread_id));
    report.insert("createdAt".into(), json!(crate::time::now_iso()));
    match insert(state, &report, item["runId"].as_str(), None).await {
        Ok(_) => {}
        Err(Refused::Off) => {
            settle("cancelled", item["preview"]["trace"].clone()).await?;
            return Err(AnswerError::FeedbackOff);
        }
        Err(_) => return Err(AnswerError::RecordFailed),
    }
    let sent = deliver(state, report_id)
        .await
        .map_err(|_| AnswerError::RecordFailed)?;
    // Telemetry off keeps the report on this machine, so the card says not sent.
    if sent {
        settle("sent", trace).await
    } else {
        settle("cancelled", item["preview"]["trace"].clone()).await
    }
}
