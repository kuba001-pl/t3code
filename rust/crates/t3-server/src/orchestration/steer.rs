//! Steering a running turn: how a send joins active work (`resolveMessageDispatch`) and
//! `dispatchSteerIntoRun`. Agents that cannot steer in place restart the turn on a new attempt
//! (`provider-turn.restart`): the worker interrupts the running turn, waits for its end, then
//! starts the run's new attempt with the steering message.

use rusqlite::{Connection, OptionalExtension};
use serde_json::{Map, Value, json};
use t3_protocol::commands::{DeliveryIntent, DispatchMode, MessageDispatch};

use super::engine::Refusal;
use super::handoff_turn::{self, Records};
use super::sink::{Effect, Event, read_payload};
use super::{commands, goal_command, handoff, ids, mutations, str_field};
use crate::provider::LiveSessions;

/// `PROVIDER_SEND_TURN_MAX_INPUT_CHARS`.
const MAX_INPUT_CHARS: usize = 120_000;

fn sql(error: rusqlite::Error) -> Refusal {
    Refusal(error.to_string())
}

/// Where a send to a busy thread goes.
pub enum Route {
    /// Behind the active run; `steer_when_ready` parks a steer until that run's turn starts.
    Queue {
        steer_when_ready: Option<String>,
        stop: Option<QueuedStop>,
    },
    /// Into the target run (`steer_active` / `restart_active`).
    Steer { target: String, force_restart: bool },
}

/// The run a queued message stops to go first (`queuedRunStop`).
pub struct QueuedStop {
    pub run_id: String,
    pub reason: &'static str,
    /// The message replaces the stopped turn, so an older held queue does not hold it.
    pub skips_held: bool,
}

enum Mode {
    Queue,
    Start,
    Steer(String),
    Restart(String),
}

/// What a steer carries into the run.
pub struct SteerInput<'a> {
    pub settings: &'a Map<String, Value>,
    pub command_id: &'a str,
    pub promoted: bool,
    pub thread_id: &'a str,
    pub message_id: &'a str,
    pub text: &'a str,
    pub attachments: Value,
    pub context: Option<Value>,
    pub created_by: Value,
    pub creation_source: Value,
    pub model_selection: Value,
    /// `scheduledTaskId`, `senderThreadId`, `linkedSender` and `idleCompaction` when set.
    pub sender: Map<String, Value>,
    /// `delegatedCompletion` or `notification` when this is a background result, not a person's
    /// own steer: only the latter carries the picker's selection.
    pub notice: Option<(&'static str, Value)>,
}

/// The sender fields a steered message keeps from its command or queued message.
pub fn sender_fields(source: &Value) -> Map<String, Value> {
    [
        "scheduledTaskId",
        "senderThreadId",
        "linkedSender",
        "idleCompaction",
    ]
    .into_iter()
    .filter_map(|key| {
        source
            .get(key)
            .filter(|value| !value.is_null())
            .map(|value| (key.to_owned(), value.clone()))
    })
    .collect()
}

fn payload(
    connection: &Connection,
    table: &str,
    column: &str,
    id: &str,
) -> Result<Option<Value>, Refusal> {
    read_payload(connection, table, column, id).map_err(sql)
}

fn run_by_id(
    connection: &Connection,
    active: &Value,
    run_id: &str,
) -> Result<Option<Value>, Refusal> {
    if str_field(active, "id") == Some(run_id) {
        return Ok(Some(active.clone()));
    }
    payload(
        connection,
        "orchestration_v2_projection_runs",
        "run_id",
        run_id,
    )
}

pub(super) fn queued_message(
    connection: &Connection,
    message_id: &str,
) -> Result<Option<Value>, Refusal> {
    message(connection, message_id)
}

fn message(connection: &Connection, message_id: &str) -> Result<Option<Value>, Refusal> {
    payload(
        connection,
        "orchestration_v2_projection_messages",
        "message_id",
        message_id,
    )
}

fn attachment_count(message: &Value) -> usize {
    message["attachments"].as_array().map_or(0, Vec::len)
}

/// `isNativeMaintenanceCommand`.
pub(crate) fn is_native_maintenance(text: &str, attachments: usize) -> bool {
    attachments == 0 && matches!(text.trim().to_lowercase().as_str(), "/compact" | "/logout")
}

/// `isSlashCommand`: `^/[\w:-]+(?:\s|$)`.
pub fn is_slash_command(text: &str, attachments: usize) -> bool {
    let Some(rest) = text.trim().strip_prefix('/') else {
        return false;
    };
    attachments == 0 && {
        let name: String = rest
            .chars()
            .take_while(|c| c.is_alphanumeric() || matches!(c, '_' | ':' | '-'))
            .collect();
        !name.is_empty()
            && rest[name.len()..]
                .chars()
                .next()
                .is_none_or(char::is_whitespace)
    }
}

/// `ensureSteeringMessage`.
fn ensure_steering_message(text: &str, attachments: usize) -> Result<(), Refusal> {
    let length = text.encode_utf16().count();
    if length > MAX_INPUT_CHARS {
        return Err(Refusal(format!(
            "Message exceeds {} characters after expanding quotes (it has {}). Shorten it and try again.",
            group(MAX_INPUT_CHARS),
            group(length)
        )));
    }
    if is_native_maintenance(text, attachments) {
        return Err(Refusal(if text.trim().eq_ignore_ascii_case("/compact") {
            "Context compaction must run as a separate turn. Queue it or wait for the active turn to finish.".into()
        } else {
            "Signing out must run as a separate turn. Queue it or wait for the active turn to finish.".into()
        }));
    }
    if goal_command::parse(text, attachments).is_some() {
        return Err(Refusal(
            "Goal commands must run as a separate turn. Queue it or wait for the active turn to finish."
                .into(),
        ));
    }
    Ok(())
}

/// `toLocaleString("en-US")`.
fn group(value: usize) -> String {
    let digits = value.to_string();
    let mut out = String::new();
    for (index, digit) in digits.chars().enumerate() {
        if index > 0 && (digits.len() - index).is_multiple_of(3) {
            out.push(',');
        }
        out.push(digit);
    }
    out
}

/// The running provider turn of an attempt.
fn running_turn(
    connection: &Connection,
    thread_id: &str,
    attempt_id: &str,
) -> Result<Option<Value>, Refusal> {
    connection
        .query_row(
            "SELECT payload_json FROM orchestration_v2_projection_provider_turns
             WHERE thread_id = ?1 AND run_attempt_id = ?2 AND status = 'running'
             ORDER BY ordinal LIMIT 1",
            [thread_id, attempt_id],
            |row| row.get::<_, String>(0),
        )
        .optional()
        .map_err(sql)?
        .map(|text| super::parse_payload(&text).map_err(sql))
        .transpose()
}

/// `latestProviderTurnForAttempt` over the turns of the run's root node.
pub(super) fn latest_turn(
    connection: &Connection,
    thread_id: &str,
    run: &Value,
) -> Result<Option<Value>, Refusal> {
    let (Some(node_id), Some(attempt_id)) = (
        str_field(run, "rootNodeId"),
        str_field(run, "activeAttemptId"),
    ) else {
        return Ok(None);
    };
    connection
        .query_row(
            "SELECT payload_json FROM orchestration_v2_projection_provider_turns
             WHERE thread_id = ?1 AND node_id = ?2 AND run_attempt_id = ?3
             ORDER BY ordinal DESC LIMIT 1",
            [thread_id, node_id, attempt_id],
            |row| row.get::<_, String>(0),
        )
        .optional()
        .map_err(sql)?
        .map(|text| super::parse_payload(&text).map_err(sql))
        .transpose()
}

/// `hasRunInterruptRequest`: Stop reached the run.
pub fn stop_reached(
    connection: &Connection,
    thread_id: &str,
    run_id: &str,
) -> Result<bool, Refusal> {
    connection
        .query_row(
            "SELECT EXISTS (SELECT 1 FROM orchestration_v2_projection_turn_items
             WHERE thread_id = ?1 AND run_id = ?2 AND type = 'run_interrupt_request'
               AND status <> 'cancelled')",
            [thread_id, run_id],
            |row| row.get(0),
        )
        .map_err(sql)
}

fn provider_thread(connection: &Connection, run: &Value) -> Result<Option<Value>, Refusal> {
    match str_field(run, "providerThreadId") {
        Some(id) => payload(
            connection,
            "orchestration_v2_projection_provider_threads",
            "provider_thread_id",
            id,
        ),
        None => Ok(None),
    }
}

fn session(connection: &Connection, run: &Value) -> Result<Option<Value>, Refusal> {
    let Some(thread) = provider_thread(connection, run)? else {
        return Ok(None);
    };
    match str_field(&thread, "providerSessionId") {
        Some(id) => payload(
            connection,
            "orchestration_v2_projection_provider_sessions",
            "provider_session_id",
            id,
        ),
        None => Ok(None),
    }
}

/// `providerTurnCapabilities`.
fn turn_capabilities(connection: &Connection, run: &Value) -> Result<Option<Value>, Refusal> {
    Ok(session(connection, run)?
        .and_then(|session| session.pointer("/capabilities/turns").cloned()))
}

fn capable(turns: &Value, key: &str) -> bool {
    turns[key] == json!(true)
}

/// `providerSwitchWaitsForTurn`.
fn switch_waits_for_turn(turns: &Value) -> bool {
    capable(turns, "supportsQueuedMessages")
        && !(capable(turns, "supportsInterrupt")
            && capable(turns, "supportsSteeringByInterruptRestart"))
}

/// `decideSteeringExecution`: `true` for an interrupt-restart, `false` for steering in place.
fn steering_restarts(turns: &Value, force_restart: bool) -> Result<bool, Refusal> {
    if !force_restart && capable(turns, "supportsActiveSteering") {
        return Ok(false);
    }
    if capable(turns, "supportsInterrupt") && capable(turns, "supportsSteeringByInterruptRestart") {
        return Ok(true);
    }
    Err(Refusal(if force_restart {
        "providerInstanceId cannot satisfy a required interrupt-and-restart".into()
    } else {
        "providerInstanceId cannot steer active turns directly or by interrupt-and-restart".into()
    }))
}

fn is_status(run: &Value, statuses: &[&str]) -> bool {
    str_field(run, "status").is_some_and(|status| statuses.contains(&status))
}

/// Whether the run's own message is a maintenance command, which nothing interrupts.
fn runs_maintenance(connection: &Connection, run: &Value) -> Result<bool, Refusal> {
    Ok(message(
        connection,
        str_field(run, "userMessageId").unwrap_or_default(),
    )?
    .is_some_and(|m| {
        is_native_maintenance(
            str_field(&m, "text").unwrap_or_default(),
            attachment_count(&m),
        )
    }))
}

/// The stop a goal command needs before it can run.
fn goal_stop(
    connection: &Connection,
    goal: &goal_command::GoalCommand,
    target: &Value,
) -> Result<Option<QueuedStop>, Refusal> {
    let run_id = str_field(target, "id").unwrap_or_default();
    let provider_thread = payload(
        connection,
        "orchestration_v2_projection_provider_threads",
        "provider_thread_id",
        str_field(target, "providerThreadId").unwrap_or_default(),
    )?
    .unwrap_or_default();
    let stops = is_live_run(target)
        && goal.stops_active_run(&provider_thread["goal"])
        && !runs_maintenance(connection, target)?
        && !stop_reached(
            connection,
            str_field(target, "threadId").unwrap_or_default(),
            run_id,
        )?;
    Ok(stops.then(|| QueuedStop {
        run_id: run_id.to_owned(),
        reason: "Stopped to apply /goal",
        skips_held: false,
    }))
}

/// The running turn a delegated task's result or question, or a background notice for a running
/// goal, joins instead of waiting for the next one. Such a wake never interrupts a turn.
pub fn wake_target(
    connection: &Connection,
    command: &MessageDispatch,
    live_sessions: &LiveSessions,
) -> Result<Option<String>, Refusal> {
    let thread_id = command.thread_id.as_str();
    let extra = |key: &str| command.extra.get(key).filter(|value| !value.is_null());
    // A declined steer would be lost when steered again; a notice that reads like a command
    // cannot steer.
    if extra("freshContext") == Some(&json!(true))
        || extra("steerFollowUpOfRunId").is_some()
        || is_slash_command(&command.text, command.attachments.len())
    {
        return Ok(None);
    }
    let source = extra("notification").map_or(&Value::Null, |notice| &notice["source"]);
    let kind = str_field(source, "kind");
    let goal_notice = commands::enum_text(&command.creation_source).as_deref() == Some("server")
        && (kind == Some("command")
            || (kind == Some("monitor") && source.get("pullRequest").is_some()));
    let wakes = match extra("delegatedCompletion") {
        Some(completion) => {
            let tasks = super::delegation::subagents(connection, thread_id)?;
            super::delivery::task_ids_of(completion).iter().all(|id| {
                tasks
                    .iter()
                    .any(|task| task["id"] == id.as_str() && task["completionWake"] == "always")
            })
        }
        None => kind == Some("delegated_task") || goal_notice,
    };
    if !wakes {
        return Ok(None);
    }
    let Some(active) = mutations::runs(connection, thread_id)?
        .into_iter()
        .find(|run| is_status(run, &["running"]))
    else {
        return Ok(None);
    };
    let turn_runs = match str_field(&active, "activeAttemptId") {
        Some(attempt) => running_turn(connection, thread_id, attempt)?.is_some(),
        None => false,
    };
    let Some(provider_thread) = provider_thread(connection, &active)?.filter(|_| turn_runs) else {
        return Ok(None);
    };
    let session_live = str_field(&provider_thread, "providerSessionId")
        .is_some_and(|id| live_sessions.ids.iter().any(|live| live == id));
    if !session_live
        || (goal_notice && provider_thread["goal"]["status"] != "active")
        || runs_maintenance(connection, &active)?
        || !turn_capabilities(connection, &active)?.is_some_and(|turns| {
            capable(&turns, "supportsActiveSteering")
                && !capable(&turns, "activeSteeringInterruptsTools")
        })
    {
        return Ok(None);
    }
    let run_id = str_field(&active, "id").unwrap_or_default().to_owned();
    Ok((!stop_reached(connection, thread_id, &run_id)?).then_some(run_id))
}

/// The run a steer names although no run is active any more. One that completed gives the message
/// a turn of its own; any other cannot be steered.
pub fn ended_target(
    connection: &Connection,
    command: &MessageDispatch,
    thread: &Value,
    settings: &Map<String, Value>,
) -> Result<Option<String>, Refusal> {
    let DispatchMode::SteerActive { target_run_id } = &command.dispatch_mode else {
        return Ok(None);
    };
    let attachments = command.attachments.len();
    let selected = match &command.model_selection {
        Some(selection) => selection.instance_id.as_str(),
        None => str_field(&thread["modelSelection"], "instanceId").unwrap_or_default(),
    };
    let extra = |key: &str| command.extra.get(key).filter(|value| !value.is_null());
    if command.delivery_intent.is_some()
        || is_slash_command(&command.text, attachments)
        || goal_command::native(settings, selected, &command.text, attachments).is_some()
        || extra("freshContext") == Some(&json!(true))
        || extra("outputSchema").is_some()
    {
        return Ok(None);
    }
    let takes_a_turn = match run_by_id(connection, &Value::Null, target_run_id)? {
        Some(target) => {
            is_status(&target, &["completed"]) || runs_maintenance(connection, &target)?
        }
        None => false,
    };
    Ok((!takes_a_turn).then(|| target_run_id.clone()))
}

/// `resolveMessageDispatch` and the dispatch-mode adjustments before `dispatchSteerIntoRun`, for a
/// send while `active` (the latest active run, capture hold included) owns the thread.
pub fn route(
    connection: &Connection,
    command: &MessageDispatch,
    active: &Value,
    settings: &Map<String, Value>,
) -> Result<Route, Refusal> {
    let thread_id = command.thread_id.as_str();
    let attachments = command.attachments.len();
    let active_id = str_field(active, "id").unwrap_or_default().to_owned();
    let auto = command.delivery_intent == Some(DeliveryIntent::Auto);
    // `resolveDeliveryIntent`.
    let mut mode = match command.delivery_intent {
        None => match &command.dispatch_mode {
            DispatchMode::SteerActive { target_run_id } => Mode::Steer(target_run_id.clone()),
            DispatchMode::RestartActive { target_run_id } => Mode::Restart(target_run_id.clone()),
            DispatchMode::QueueAfterActive => Mode::Queue,
            _ => Mode::Start,
        },
        Some(DeliveryIntent::Steer) => Mode::Steer(active_id),
        Some(DeliveryIntent::Restart) => Mode::Restart(active_id),
        Some(DeliveryIntent::Auto) => {
            let turn = match str_field(active, "activeAttemptId") {
                Some(attempt) => running_turn(connection, thread_id, attempt)?,
                None => None,
            };
            if is_status(active, &["preparing", "starting"]) || turn.is_none() {
                Mode::Queue
            } else {
                match turn_capabilities(connection, active)? {
                    Some(turns) if capable(&turns, "supportsActiveSteering") => {
                        Mode::Steer(active_id)
                    }
                    Some(turns) if capable(&turns, "supportsQueuedMessages") => Mode::Queue,
                    Some(turns) if capable(&turns, "supportsSteeringByInterruptRestart") => {
                        Mode::Restart(active_id)
                    }
                    _ => Mode::Queue,
                }
            }
        }
    };
    // A steer that switches provider needs a new turn; a provider that cannot restart its turn
    // for new input takes it after the turn.
    if command.delivery_intent.is_none()
        && let (DispatchMode::SteerActive { target_run_id }, Some(selection)) =
            (&command.dispatch_mode, &command.model_selection)
        && let Some(target) = run_by_id(connection, active, target_run_id)?
        && mutations::is_active_run(&target)
        && str_field(&target, "providerInstanceId") != Some(selection.instance_id.as_str())
        && !stop_reached(connection, thread_id, target_run_id)?
    {
        let turns = match turn_capabilities(connection, &target)? {
            Some(turns) => turns,
            None => crate::provider::acp_capabilities()["turns"].clone(),
        };
        if switch_waits_for_turn(&turns) {
            mode = Mode::Queue;
        }
    }
    // A goal command never joins a running turn: one that starts or ends goal work stops it.
    let selected = match &command.model_selection {
        Some(selection) => selection.instance_id.clone(),
        None => {
            let thread = mutations::load_thread(connection, thread_id)?;
            str_field(&thread["modelSelection"], "instanceId")
                .unwrap_or_default()
                .to_owned()
        }
    };
    if let Some(goal) = goal_command::native(settings, &selected, &command.text, attachments) {
        let target = match &mode {
            Mode::Steer(id) | Mode::Restart(id) => run_by_id(connection, active, id)?,
            Mode::Queue if command.delivery_intent.is_some() => Some(active.clone()),
            _ => None,
        };
        let stop = match target {
            Some(target) => goal_stop(connection, &goal, &target)?,
            None => None,
        };
        return Ok(Route::Queue {
            steer_when_ready: None,
            stop,
        });
    }
    // `resolveMessageDispatchIntent`, then commands never steer.
    if let Mode::Steer(target_id) = &mode {
        if let Some(target) = run_by_id(connection, active, target_id)? {
            let maintenance = runs_maintenance(connection, &target)?;
            // A provider that can neither steer nor restart takes the message after the turn.
            let waits = mutations::is_active_run(&target)
                && turn_capabilities(connection, &target)?.is_some_and(|turns| {
                    !capable(&turns, "supportsActiveSteering") && switch_waits_for_turn(&turns)
                });
            if maintenance || waits {
                mode = Mode::Queue;
            }
        }
        if matches!(mode, Mode::Steer(_)) && is_slash_command(&command.text, attachments) {
            mode = Mode::Queue;
        }
    }
    // A steer that arrives after the turn finished starts its own turn.
    if let Mode::Steer(target_id) | Mode::Restart(target_id) = &mode {
        let restart = matches!(mode, Mode::Restart(_));
        if let Some(target) = run_by_id(connection, active, target_id)? {
            let turn = latest_turn(connection, thread_id, &target)?;
            let turn_status = turn
                .as_ref()
                .and_then(|t| str_field(t, "status"))
                .map(str::to_owned);
            let too_late = is_status(&target, &["completed"])
                || (restart && !mutations::is_active_run(&target))
                || (is_status(&target, &["running", "waiting"])
                    && turn_status.as_deref().is_some_and(|status| {
                        status == "completed"
                            || (restart && status != "pending" && status != "running")
                    }));
            if too_late {
                mode = Mode::Start;
            }
        }
    }
    if let Mode::Steer(target_id) | Mode::Restart(target_id) = &mode
        && auto
        && stop_reached(connection, thread_id, target_id)?
    {
        mode = Mode::Queue;
    }
    if let Mode::Restart(target_id) = &mode
        && stop_reached(connection, thread_id, target_id)?
    {
        mode = Mode::Start;
    }
    let fresh = command.extra.get("freshContext") == Some(&json!(true));
    if (fresh
        || command
            .extra
            .get("outputSchema")
            .is_some_and(|s| !s.is_null()))
        && matches!(mode, Mode::Steer(_) | Mode::Restart(_))
    {
        mode = Mode::Queue;
    }
    // A steer before the target's provider turn runs waits for it (`steerWhenReadyRunId`).
    if let Mode::Steer(target_id) = &mode
        && let Some(target) = run_by_id(connection, active, target_id)?
    {
        let not_running_yet = is_status(&target, &["preparing", "starting"])
            || (is_status(&target, &["running"])
                && match str_field(&target, "activeAttemptId") {
                    Some(attempt) => running_turn(connection, thread_id, attempt)?.is_none(),
                    None => true,
                });
        if not_running_yet && !stop_reached(connection, thread_id, target_id)? {
            steering_restarts(&crate::provider::acp_capabilities()["turns"], false)?;
            ensure_steering_message(&command.text, attachments)?;
            return Ok(Route::Queue {
                steer_when_ready: Some(target_id.clone()),
                stop: None,
            });
        }
    }
    if let Mode::Restart(target_id) = &mode
        && let Some(target) = run_by_id(connection, active, target_id)?
        && is_status(&target, &["running"])
        && turn_capabilities(connection, &target)?.is_some_and(|turns| {
            capable(&turns, "supportsInterrupt")
                && capable(&turns, "supportsQueuedMessages")
                && !capable(&turns, "supportsSteeringByInterruptRestart")
        })
        && !is_native_maintenance(&command.text, attachments)
        && !runs_maintenance(connection, &target)?
    {
        return Ok(Route::Queue {
            steer_when_ready: None,
            stop: Some(QueuedStop {
                run_id: target_id.clone(),
                reason: "Stopped to send a new message",
                skips_held: true,
            }),
        });
    }
    Ok(match mode {
        Mode::Steer(target) => Route::Steer {
            target,
            force_restart: false,
        },
        Mode::Restart(target) => Route::Steer {
            target,
            force_restart: true,
        },
        Mode::Queue | Mode::Start => Route::Queue {
            steer_when_ready: None,
            stop: None,
        },
    })
}

/// `dispatchSteerIntoRun` for an agent that restarts its turn to take a steer.
#[allow(clippy::too_many_lines)]
pub fn steer_into_run(
    connection: &Connection,
    input: &SteerInput<'_>,
    target_id: &str,
    force_restart: bool,
    live_sessions: &LiveSessions,
) -> Result<(Vec<Event>, Vec<Effect>), Refusal> {
    let thread_id = input.thread_id;
    let attachments = input.attachments.as_array().map_or(0, Vec::len);
    let target = payload(
        connection,
        "orchestration_v2_projection_runs",
        "run_id",
        target_id,
    )?
    .filter(|run| str_field(run, "threadId") == Some(thread_id))
    .ok_or_else(|| Refusal(format!("Target run {target_id} was not found.")))?;
    ensure_steering_message(input.text, attachments)?;
    if !force_restart && is_slash_command(input.text, attachments) {
        return Err(Refusal(
            "Commands must run as a separate turn. Queue it or wait for the active turn to finish."
                .into(),
        ));
    }
    if let Some(target_message) = message(
        connection,
        str_field(&target, "userMessageId").unwrap_or_default(),
    )? && is_native_maintenance(
        str_field(&target_message, "text").unwrap_or_default(),
        attachment_count(&target_message),
    ) {
        return Err(Refusal(
            if str_field(&target_message, "text")
                .unwrap_or_default()
                .trim()
                .eq_ignore_ascii_case("/compact")
            {
                "Wait for context compaction to finish before steering the thread.".into()
            } else {
                "Wait for sign-out to finish before steering the thread.".into()
            },
        ));
    }
    let Some(root_node_id) = str_field(&target, "rootNodeId").map(str::to_owned) else {
        return Err(Refusal(format!("Target run {target_id} has no root node.")));
    };
    let status = str_field(&target, "status").unwrap_or_default();
    if status != "running" {
        return Err(Refusal(format!(
            "Target run {target_id} is {status} and cannot be steered."
        )));
    }
    if stop_reached(connection, thread_id, target_id)? {
        return Err(Refusal(format!(
            "Target run {target_id} is stopping and cannot be steered."
        )));
    }
    let provider_thread = provider_thread(connection, &target)?;
    let provider_session_id = provider_thread
        .as_ref()
        .and_then(|thread| str_field(thread, "providerSessionId"))
        .map(str::to_owned)
        .ok_or_else(|| {
            Refusal(format!(
                "Provider thread {} has no active provider session for steering.",
                str_field(&target, "providerThreadId").unwrap_or("null")
            ))
        })?;
    let provider_thread = provider_thread.unwrap_or_default();
    let provider_thread_id = str_field(&provider_thread, "id")
        .unwrap_or_default()
        .to_owned();
    let attempt_id = str_field(&target, "activeAttemptId")
        .unwrap_or_default()
        .to_owned();
    let provider_turn = running_turn(connection, thread_id, &attempt_id)?.ok_or_else(|| {
        Refusal(format!(
            "No running provider turn found for active run {target_id}."
        ))
    })?;
    if !live_sessions.ids.contains(&provider_session_id) {
        return Err(Refusal(format!(
            "Provider session {provider_session_id} is not active."
        )));
    }
    let session = payload(
        connection,
        "orchestration_v2_projection_provider_sessions",
        "provider_session_id",
        &provider_session_id,
    )?
    .unwrap_or_default();
    let selection_changed =
        !super::switch::same_selection(&target["modelSelection"], &input.model_selection);
    let instance_changed = target["providerInstanceId"] != input.model_selection["instanceId"];
    // `planSelectionTransition`: an ACP agent switches models only when its session says it can.
    if selection_changed
        && !instance_changed
        && !matches!(
            str_field(&session, "driver"),
            Some("codex" | "claudeAgent" | "pi" | "muse" | "cursor" | "opencode")
        )
        && target["modelSelection"]["model"] != input.model_selection["model"]
        && session["capabilities"]["sessions"]["supportsModelSwitchInSession"] != json!(true)
    {
        return Err(Refusal(
            "The active ACP session does not expose a model-switch capability.".into(),
        ));
    }
    let turns = &session["capabilities"]["turns"];
    // A provider that cannot take attachments mid-turn restarts the turn for them.
    let attachments_need_restart =
        attachments > 0 && turns["activeSteeringAcceptsAttachments"] == json!(false);
    // Same-provider selections apply on the next turn (`apply_on_next_turn`): one that steers
    // in place carries it, one that restarts its turn starts the new attempt with it. Another
    // provider always restarts the turn.
    let restarts = steering_restarts(
        turns,
        force_restart || attachments_need_restart || instance_changed,
    )?;
    if !restarts {
        return steer_in_place(
            connection,
            input,
            &target,
            &root_node_id,
            &provider_thread_id,
            &provider_session_id,
            &provider_turn,
        );
    }

    let now = crate::time::now_iso();
    let instance_id = str_field(&input.model_selection, "instanceId")
        .unwrap_or_default()
        .to_owned();
    let target_instance = str_field(&target, "providerInstanceId").map(str::to_owned);
    let current_attempt = payload(
        connection,
        "orchestration_v2_projection_run_attempts",
        "attempt_id",
        &attempt_id,
    )?;
    let current_root = payload(
        connection,
        "orchestration_v2_projection_nodes",
        "node_id",
        &root_node_id,
    )?;
    let attempt_ordinal: i64 = connection
        .query_row(
            "SELECT COALESCE(MAX(attempt_ordinal), 0) + 1 FROM orchestration_v2_projection_run_attempts
             WHERE run_id = ?1",
            [target_id],
            |row| row.get(0),
        )
        .map_err(sql)?;
    let next_attempt_id = ids::attempt(target_id, attempt_ordinal);
    let next_root_id = ids::root_node_attempt(target_id, attempt_ordinal);
    let thread = mutations::load_thread(connection, thread_id)?;
    let rebound = if instance_changed {
        Some(rebind(
            connection,
            input,
            &thread,
            &target,
            &provider_thread,
            attempt_ordinal,
            &now,
        )?)
    } else {
        None
    };
    let handoff = rebound
        .as_ref()
        .and_then(|rebound| rebound.handoff.as_ref());
    let old_thread_id = provider_thread_id;
    let provider_thread_id = rebound
        .as_ref()
        .and_then(|rebound| str_field(&rebound.provider_thread, "id"))
        .unwrap_or(&old_thread_id)
        .to_owned();
    let cwd = match str_field(&thread, "worktreePath") {
        Some(worktree) => worktree.to_owned(),
        None => commands::project_root(
            connection,
            str_field(&thread, "projectId").unwrap_or_default(),
        )?,
    };
    let scope_id = ids::root_scope(thread_id);
    let mut events = Vec::new();
    let old = |event: Event| {
        event
            .run(Some(target_id))
            .node(Some(&root_node_id))
            .instance(target_instance.as_deref())
    };
    let new = |event: Event| {
        event
            .run(Some(target_id))
            .node(Some(&next_root_id))
            .instance(Some(&instance_id))
    };
    if let Some(mut attempt) = current_attempt {
        attempt["status"] = json!("superseded");
        attempt["completedAt"] = json!(now);
        events.push(old(Event::new(
            thread_id,
            "run-attempt.updated",
            &now,
            attempt,
        )));
    }
    if let Some(mut root) = current_root {
        root["status"] = json!("interrupted");
        root["completedAt"] = json!(now);
        events.push(old(Event::new(thread_id, "node.updated", &now, root)));
    }
    if selection_changed {
        events.push(super::switch::selected(
            &thread,
            &input.model_selection,
            instance_changed,
            &now,
        ));
    }
    if let Some(rebound) = &rebound {
        events.push(
            Event::new(
                thread_id,
                "provider-thread.updated",
                &now,
                commands::canonical_provider_thread(rebound.provider_thread.clone()),
            )
            .driver(str_field(&rebound.provider_thread, "driver"))
            .instance(Some(&instance_id)),
        );
    }
    if let Some(handoff) = handoff {
        for (kind, payload) in [
            ("context-handoff.updated", &handoff.prepared),
            ("context-transfer.created", &handoff.transfer),
        ] {
            events.push(
                Event::new(thread_id, kind, &now, payload.clone())
                    .run(Some(target_id))
                    .instance(Some(&instance_id)),
            );
        }
    }
    let mut run = target.clone();
    run["providerInstanceId"] = json!(instance_id);
    run["modelSelection"] = input.model_selection.clone();
    run["providerThreadId"] = json!(provider_thread_id);
    run["rootNodeId"] = json!(next_root_id);
    run["activeAttemptId"] = json!(next_attempt_id);
    run["userMessageId"] = json!(input.message_id);
    run["status"] = json!("starting");
    run["contextHandoffId"] = handoff.map_or_else(
        || super::or_null(&target, "contextHandoffId"),
        |handoff| handoff.prepared["id"].clone(),
    );
    events.push(new(Event::new(thread_id, "run.updated", &now, run)));
    events.push(new(Event::new(
        thread_id,
        "run-attempt.created",
        &now,
        json!({
            "id": next_attempt_id,
            "runId": target_id,
            "attemptOrdinal": attempt_ordinal,
            "rootNodeId": next_root_id,
            "providerInstanceId": instance_id,
            "providerThreadId": provider_thread_id,
            "providerTurnId": null,
            "reason": "steering_restart",
            "status": "pending",
            "startedAt": null,
            "completedAt": null,
        }),
    )));
    events.push(new(Event::new(
        thread_id,
        "node.updated",
        &now,
        json!({
            "id": next_root_id,
            "threadId": thread_id,
            "runId": target_id,
            "parentNodeId": null,
            "rootNodeId": next_root_id,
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
    )));
    events.push(new(Event::new(
        thread_id,
        "checkpoint-scope.created",
        &now,
        json!({
            "id": scope_id,
            "threadId": thread_id,
            "runId": target_id,
            "nodeId": next_root_id,
            "parentScopeId": null,
            "providerThreadId": provider_thread_id,
            "kind": "root_run",
            "ordinalWithinParent": 0,
            "advancesAppRunCount": true,
            "cwd": cwd,
            "createdAt": now,
        }),
    )));
    let mut ordinal = commands::next_turn_item_ordinal(connection, thread_id)?;
    // The restart replaces the run's input, so the wake it was running can no longer be settled
    // when it ends. Its provider turn was running, so the wake already landed.
    if let Some(wake) = str_field(&target, "userMessageId") {
        events.extend(super::delivery::accept_events(
            connection, thread_id, wake, &now,
        )?);
    }
    if let Some(handoff) = handoff {
        events.push(
            super::fork_dispatch::HandoffItem {
                thread_id,
                run: target_id,
                node: &next_root_id,
                provider_thread_id: &provider_thread_id,
                ordinal,
                title: "Provider handoff",
                handoff: &handoff.prepared,
                source_runs: &handoff.covered.iter().collect::<Vec<_>>(),
                instance: &instance_id,
                model: &input.model_selection["model"],
                now: &now,
            }
            .event(),
        );
        ordinal += 1;
    }
    events.extend(super::secret_request::dismiss_pending(
        connection, thread_id, &target, &now,
    )?);
    let mut steering = steering_message(
        input,
        &super::delegation::subagents(connection, thread_id)?,
        target_id,
        &next_root_id,
        None,
        &provider_thread_id,
        &now,
        ordinal,
    );
    // `modelSwitchSince`: the restarted run is the latest the timeline shows.
    if selection_changed && handoff.is_none() {
        steering[1].payload["modelSwitch"] =
            json!({"from": target["modelSelection"], "to": input.model_selection});
    }
    events.extend(steering.into_iter().map(new));
    let mut request = json!({
        "type": "provider-turn.restart",
        "providerSessionId": provider_session_id,
        "providerThreadId": old_thread_id,
        "providerTurnId": provider_turn["id"],
        "interruptedAttemptId": attempt_id,
        "runId": target_id,
    });
    if let Some(rebound) = &rebound {
        request["sessionTransition"] = if handoff.is_some() {
            json!({"type": "detach"})
        } else {
            json!({
                "type": "replace",
                "replacementProviderSessionId": rebound.provider_thread["providerSessionId"],
            })
        };
    }
    let effects = vec![Effect {
        id: format!(
            "effect:{}:provider-turn.restart:{}",
            input.command_id,
            str_field(&provider_turn, "id").unwrap_or_default()
        ),
        command_id: input.command_id.to_owned(),
        thread_id: thread_id.to_owned(),
        request,
    }];
    Ok((events, effects))
}

/// Where a run continues once a steer moves it to another provider.
struct Rebound {
    provider_thread: Value,
    handoff: Option<SteerHandoff>,
}

struct SteerHandoff {
    prepared: Value,
    transfer: Value,
    covered: Vec<Value>,
}

/// The provider thread a steer to another instance restarts the run on: the same native thread
/// when both share its history (two accounts on one home), else the target's own with a summary
/// of everything up to and including the run it interrupts.
fn rebind(
    connection: &Connection,
    input: &SteerInput<'_>,
    thread: &Value,
    target: &Value,
    provider_thread: &Value,
    attempt_ordinal: i64,
    now: &str,
) -> Result<Rebound, Refusal> {
    use super::queued_start::{Transition, plan_switch, thread_sessions};
    let thread_id = input.thread_id;
    let instance = str_field(&input.model_selection, "instanceId").unwrap_or_default();
    if super::provider_gate::adapter(input.settings, instance)?["enabled"] != json!(true) {
        return Err(Refusal(
            "The target provider instance is unavailable.".into(),
        ));
    }
    let candidates = super::switch::provider_threads(connection, thread_id)?;
    let plan = plan_switch(
        input.settings,
        thread,
        &target["modelSelection"],
        &input.model_selection,
        &thread_sessions(connection, thread_id)?,
        &candidates,
    )?;
    let driver = commands::instance_driver(input.settings, instance);
    let new_session = || crate::provider::session_id_for(&driver, instance, thread_id);
    if plan.transition == Transition::RestartAndResume
        && !provider_thread["nativeThreadRef"].is_null()
    {
        let mut resumed = provider_thread.clone();
        resumed["providerInstanceId"] = json!(instance);
        resumed["providerSessionId"] = json!(new_session());
        resumed["status"] = json!("not_loaded");
        resumed["updatedAt"] = json!(now);
        return Ok(Rebound {
            provider_thread: resumed,
            handoff: None,
        });
    }
    let records = Records::load(connection, thread_id).map_err(sql)?;
    let boundary = records.context_boundary();
    let run_id = str_field(target, "id").unwrap_or_default();
    let run_ordinal = target["ordinal"].as_i64().unwrap_or(0);
    let mut next = match super::switch::target_provider_thread(
        &candidates,
        thread_id,
        instance,
        boundary,
    ) {
        Some(mut existing) => {
            if existing["providerSessionId"].is_null() {
                existing["providerSessionId"] = json!(new_session());
            }
            existing["lastRunOrdinal"] = json!(run_ordinal);
            existing["updatedAt"] = json!(now);
            existing
        }
        None => json!({
            "id": ids::provider_thread(&driver, &format!("pending:{run_id}:attempt:{attempt_ordinal}")),
            "driver": driver,
            "providerInstanceId": instance,
            "providerSessionId": new_session(),
            "appThreadId": thread_id,
            "ownerNodeId": null,
            "nativeThreadRef": null,
            "nativeConversationHeadRef": null,
            "status": "not_loaded",
            "firstRunOrdinal": run_ordinal,
            "lastRunOrdinal": run_ordinal,
            "handoffIds": [],
            "forkedFrom": null,
            "createdAt": now,
            "updatedAt": now,
        }),
    };
    let runs_since: Vec<String> = records
        .runs
        .iter()
        .filter(|run| run["ordinal"].as_i64().unwrap_or(0) >= boundary)
        .filter_map(|run| str_field(run, "id").map(str::to_owned))
        .collect();
    let items = handoff_turn::switch_history(
        connection,
        thread_id,
        (boundary > 0).then_some(runs_since.as_slice()),
    )
    .map_err(sql)?;
    let from = str_field(target, "providerInstanceId").unwrap_or_default();
    let transfer_id = handoff_turn::transfer_id("provider_handoff", thread_id, thread_id);
    let covered = (boundary.max(1), run_ordinal);
    let prepared = handoff::prepare_provider_handoff(
        &handoff::ProviderHandoff {
            id: handoff_turn::handoff_id(thread_id, from, instance),
            thread_id,
            source_thread_id: None,
            target_run_id: run_id,
            transfer_id: json!(transfer_id),
            from_provider_thread_ids: vec![
                str_field(provider_thread, "id")
                    .unwrap_or_default()
                    .to_owned(),
            ],
            to_provider_thread_id: str_field(&next, "id").unwrap_or_default(),
            covered,
            strategy: "full_thread_summary",
            created_at: now,
        },
        &items,
        &records.runs,
    );
    let mut handoff_ids = next["handoffIds"].as_array().cloned().unwrap_or_default();
    handoff_ids.push(prepared["id"].clone());
    next["handoffIds"] = json!(handoff_ids);
    let transfer = json!({
        "id": transfer_id,
        "type": "provider_handoff",
        "sourceThreadId": thread_id,
        "targetThreadId": thread_id,
        "sourcePoint": super::switch::handoff_source_point(&records, &candidates, thread_id, target),
        "basePoint": null,
        "sourceProviderInstanceId": from,
        "targetProviderInstanceId": instance,
        "targetRunId": run_id,
        "status": "consumed",
        "resolution": {
            "strategy": "portable_context",
            "contextHandoffId": prepared["id"],
        },
        "createdBy": input.created_by,
        "error": null,
        "createdAt": now,
        "updatedAt": now,
        "consumedAt": now,
    });
    let covered = records
        .runs
        .iter()
        .filter(|run| {
            let ordinal = run["ordinal"].as_i64().unwrap_or(0);
            ordinal >= covered.0 && ordinal <= covered.1
        })
        .cloned()
        .collect();
    Ok(Rebound {
        provider_thread: next,
        handoff: Some(SteerHandoff {
            prepared,
            transfer,
            covered,
        }),
    })
}

/// `dispatchSteerIntoRun`'s active-steering branch: the message joins the running turn and the
/// `provider-turn.steer` effect hands it to the provider.
#[allow(clippy::too_many_arguments)]
fn steer_in_place(
    connection: &Connection,
    input: &SteerInput<'_>,
    target: &Value,
    root_node_id: &str,
    provider_thread_id: &str,
    provider_session_id: &str,
    provider_turn: &Value,
) -> Result<(Vec<Event>, Vec<Effect>), Refusal> {
    let thread_id = input.thread_id;
    let target_id = str_field(target, "id").unwrap_or_default();
    let instance = str_field(target, "providerInstanceId").map(str::to_owned);
    let provider_turn_id = str_field(provider_turn, "id").unwrap_or_default();
    let now = crate::time::now_iso();
    let ordinal = commands::next_turn_item_ordinal(connection, thread_id)?;
    // The picker's selection reaches the thread now; the provider applies it on its next turn.
    let thread = mutations::load_thread(connection, thread_id)?;
    let mut events: Vec<Event> = input
        .notice
        .is_none()
        .then(|| super::switch::selection_event(&thread, &input.model_selection, &now))
        .flatten()
        .into_iter()
        .collect();
    // User steers unblock a waiting `request_secret` call; background wakes and scheduled runs
    // leave the card open.
    if input.notice.is_none()
        && input.created_by == json!("user")
        && !input.sender.contains_key("scheduledTaskId")
    {
        events.extend(super::secret_request::dismiss_pending(
            connection, thread_id, target, &now,
        )?);
    }
    let tasks = super::delegation::subagents(connection, thread_id)?;
    events.extend(
        steering_message(
            input,
            &tasks,
            target_id,
            root_node_id,
            Some(provider_turn_id),
            provider_thread_id,
            &now,
            ordinal,
        )
        .into_iter()
        .map(|event| {
            event
                .run(Some(target_id))
                .node(Some(root_node_id))
                .instance(instance.as_deref())
        }),
    );
    let latest_run_ordinal: i64 = connection
        .query_row(
            "SELECT COALESCE(MAX(ordinal), 0) FROM orchestration_v2_projection_runs
             WHERE thread_id = ?1",
            [thread_id],
            |row| row.get(0),
        )
        .map_err(sql)?;
    let mut request = json!({
        "type": "provider-turn.steer",
        "providerSessionId": provider_session_id,
        "providerThreadId": provider_thread_id,
        "providerTurnId": provider_turn_id,
        "messageId": input.message_id,
    });
    if input.notice.is_none() {
        request["modelSelection"] = input.model_selection.clone();
    }
    request["steerFollowUpAfterRunOrdinal"] = json!(latest_run_ordinal);
    let effects = vec![Effect {
        id: format!(
            "effect:{}:provider-turn.steer:{provider_turn_id}",
            input.command_id
        ),
        command_id: input.command_id.to_owned(),
        thread_id: thread_id.to_owned(),
        request,
    }];
    Ok((events, effects))
}

/// `appendSteeringMessage`: the steer's message and its timeline item.
#[allow(clippy::too_many_arguments)]
fn steering_message(
    input: &SteerInput<'_>,
    tasks: &[Value],
    run_id: &str,
    node_id: &str,
    provider_turn_id: Option<&str>,
    provider_thread_id: &str,
    now: &str,
    ordinal: i64,
) -> [Event; 2] {
    let mut message =
        json!({"createdBy": input.created_by, "creationSource": input.creation_source});
    for (key, value) in &input.sender {
        message[key] = value.clone();
    }
    for (key, value) in [
        ("id", json!(input.message_id)),
        ("threadId", json!(input.thread_id)),
        ("runId", json!(run_id)),
        ("nodeId", json!(node_id)),
        ("role", json!("user")),
        ("text", json!(input.text)),
        ("attachments", input.attachments.clone()),
    ] {
        message[key] = value;
    }
    if let Some(context) = &input.context {
        message["context"] = context.clone();
    }
    message["streaming"] = json!(false);
    message["createdAt"] = json!(now);
    message["updatedAt"] = json!(now);
    let mut item = json!({});
    for (key, value) in [
        ("id", json!(ids::user_turn_item(input.message_id))),
        ("threadId", json!(input.thread_id)),
        ("runId", json!(run_id)),
        ("nodeId", json!(node_id)),
        ("providerThreadId", json!(provider_thread_id)),
        ("providerTurnId", json!(provider_turn_id)),
        ("nativeItemRef", Value::Null),
        ("parentItemId", Value::Null),
        ("ordinal", json!(ordinal)),
        ("status", json!("completed")),
        ("title", Value::Null),
        ("startedAt", json!(now)),
        ("completedAt", json!(now)),
        ("updatedAt", json!(now)),
        ("createdBy", input.created_by.clone()),
        ("creationSource", input.creation_source.clone()),
        ("type", json!("user_message")),
        ("messageId", json!(input.message_id)),
        (
            "inputIntent",
            json!(if input.promoted {
                "promoted_queued_to_steer"
            } else {
                "steer"
            }),
        ),
        ("text", json!(input.text)),
        ("attachments", input.attachments.clone()),
    ] {
        item[key] = value;
    }
    if let Some(context) = &input.context {
        item["context"] = context.clone();
    }
    for (key, value) in &input.sender {
        item[key] = value.clone();
    }
    let mut item = commands::canonical_user_item(item);
    if let Some((key, notice)) = &input.notice {
        message[*key] = notice.clone();
        message = super::delegation::canonical_message(message);
        item = super::notification::turn_item(item, &message, tasks);
    }
    [
        Event::new(input.thread_id, "message.updated", now, message),
        Event::new(input.thread_id, "turn-item.updated", now, item),
    ]
}

fn is_live_run(run: &Value) -> bool {
    is_status(run, &["preparing", "starting", "running"])
}

/// `queued-message.promote-to-steer` (`dispatchQueuedMessagePromoteToSteer`).
#[allow(clippy::too_many_lines)]
pub fn decide_promote(
    connection: &Connection,
    command_id: &str,
    thread_id: &str,
    queued_run_id: &str,
    target_run_id: &str,
    live_sessions: &LiveSessions,
    settings: &Map<String, Value>,
) -> Result<(Vec<Event>, Vec<Effect>), Refusal> {
    let thread = mutations::load_thread(connection, thread_id)?;
    if !thread["archivedAt"].is_null() || thread.get("deletedAt").is_some_and(|d| !d.is_null()) {
        return Err(Refusal(format!("Thread {thread_id} is not active.")));
    }
    let queued_run = payload(
        connection,
        "orchestration_v2_projection_runs",
        "run_id",
        queued_run_id,
    )?
    .filter(|run| str_field(run, "threadId") == Some(thread_id) && is_status(run, &["queued"]))
    .ok_or_else(|| Refusal(format!("Queued run {queued_run_id} is not queued.")))?;
    let missing = || {
        Refusal(format!(
            "Queued run {queued_run_id} is missing message or execution state."
        ))
    };
    let root = match str_field(&queued_run, "rootNodeId") {
        Some(id) => payload(
            connection,
            "orchestration_v2_projection_nodes",
            "node_id",
            id,
        )?,
        None => None,
    }
    .ok_or_else(missing)?;
    let attempt = match str_field(&queued_run, "activeAttemptId") {
        Some(id) => payload(
            connection,
            "orchestration_v2_projection_run_attempts",
            "attempt_id",
            id,
        )?,
        None => None,
    }
    .ok_or_else(missing)?;
    let queued_message = message(
        connection,
        str_field(&queued_run, "userMessageId").unwrap_or_default(),
    )?
    .ok_or_else(missing)?;
    let present = |key: &str| queued_message.get(key).is_some_and(|v| !v.is_null());
    if present("delegatedCompletion") || present("notification") {
        return Err(Refusal(
            "Automatic completion deliveries cannot be promoted to Steer.".into(),
        ));
    }
    let now = crate::time::now_iso();
    let root_id = str_field(&root, "id").unwrap_or_default().to_owned();
    let queued_instance = str_field(&queued_run, "providerInstanceId").map(str::to_owned);
    let tag = |event: Event| {
        event
            .run(Some(queued_run_id))
            .node(Some(&root_id))
            .instance(queued_instance.as_deref())
    };
    // `queuedRunModelSelection`.
    let model_selection = if queued_message.get("followsThreadSelection") == Some(&json!(true)) {
        thread["modelSelection"].clone()
    } else {
        queued_run["modelSelection"].clone()
    };
    let text = str_field(&queued_message, "text")
        .unwrap_or_default()
        .to_owned();
    let attachments = attachment_count(&queued_message);
    let instance = str_field(&model_selection, "instanceId").unwrap_or_default();
    let goal = goal_command::native(settings, instance, &text, attachments);
    let target = payload(
        connection,
        "orchestration_v2_projection_runs",
        "run_id",
        target_run_id,
    )?
    .filter(|run| str_field(run, "threadId") == Some(thread_id));
    let target_message = match &target {
        Some(target) => message(
            connection,
            str_field(target, "userMessageId").unwrap_or_default(),
        )?,
        None => None,
    };
    let first = |events: &mut Vec<Event>| {
        let mut moved = queued_run.clone();
        moved["queuePosition"] = json!(1);
        events.push(tag(Event::new(thread_id, "run.updated", &now, moved)));
    };
    // A compacting turn cannot take steering input, so steering skips the compaction instead.
    if let (Some(target), Some(target_message)) = (&target, &target_message)
        && str_field(target_message, "role") == Some("user")
        && str_field(target_message, "text")
            .unwrap_or_default()
            .trim()
            .eq_ignore_ascii_case("/compact")
        && attachment_count(target_message) == 0
    {
        goal_command::ensure_supported(settings, instance, &text, attachments)?;
        let mut events = Vec::new();
        first(&mut events);
        let stops = is_live_run(target) && !stop_reached(connection, thread_id, target_run_id)?;
        let mut effects = Vec::new();
        stop_for_queued_command(
            connection,
            command_id,
            thread_id,
            queued_run_id,
            stops.then_some(target_run_id),
            "Skipped compaction to send a queued message",
            &now,
            &mut events,
            &mut effects,
        )?;
        return Ok((events, effects));
    }
    if queued_run.get("freshContext") == Some(&json!(true)) {
        return Err(Refusal(
            "A message that starts a fresh session can't steer the current turn.".into(),
        ));
    }
    if queued_run.get("outputSchema").is_some_and(|s| !s.is_null()) {
        return Err(Refusal(
            "A message that asks for a result can't steer the current turn.".into(),
        ));
    }
    // A steered command replaces the turn's task, so promoting one only moves it first.
    if goal.is_some() || is_slash_command(&text, attachments) {
        goal_command::ensure_supported(settings, instance, &text, attachments)?;
        let stop = match (&goal, &target) {
            (Some(goal), Some(target)) => goal_stop(connection, goal, target)?,
            _ => None,
        };
        let already_first = mutations::queued_in_delivery_order(connection, thread_id)?
            .into_iter()
            .find(|(_, automatic)| !automatic)
            .is_some_and(|(run, _)| str_field(&run, "id") == Some(queued_run_id));
        if stop.is_none() && already_first {
            return Err(Refusal(
                "Commands can't be sent into a running turn; it will run next.".into(),
            ));
        }
        let mut events = Vec::new();
        first(&mut events);
        let mut effects = Vec::new();
        stop_for_queued_command(
            connection,
            command_id,
            thread_id,
            queued_run_id,
            stop.as_ref().map(|stop| stop.run_id.as_str()),
            "Stopped to apply /goal",
            &now,
            &mut events,
            &mut effects,
        )?;
        return Ok((events, effects));
    }
    if let Some(target) = &target {
        let not_running_yet = is_status(target, &["preparing", "starting"])
            || (is_status(target, &["running"])
                && match str_field(target, "activeAttemptId") {
                    Some(attempt) => running_turn(connection, thread_id, attempt)?.is_none(),
                    None => true,
                });
        if not_running_yet && !stop_reached(connection, thread_id, target_run_id)? {
            ensure_steering_message(&text, attachments)?;
            steering_restarts(&crate::provider::acp_capabilities()["turns"], false)?;
            let mut parked = queued_run.clone();
            parked["steerWhenReadyRunId"] = json!(target_run_id);
            return Ok((
                vec![tag(Event::new(thread_id, "run.updated", &now, parked))],
                Vec::new(),
            ));
        }
    }
    let cancel = |mut value: Value| {
        value["status"] = json!("cancelled");
        value["completedAt"] = json!(now);
        value
    };
    let mut cancelled_run = queued_run.clone();
    cancelled_run["status"] = json!("cancelled");
    cancelled_run["queuePosition"] = Value::Null;
    cancelled_run["completedAt"] = json!(now);
    let mut events = vec![
        tag(Event::new(thread_id, "run.updated", &now, cancelled_run)),
        tag(Event::new(
            thread_id,
            "run-attempt.updated",
            &now,
            cancel(attempt),
        )),
        tag(Event::new(thread_id, "node.updated", &now, cancel(root))),
    ];
    let input = SteerInput {
        settings,
        command_id,
        promoted: true,
        thread_id,
        message_id: str_field(&queued_message, "id").unwrap_or_default(),
        text: &text,
        attachments: queued_message["attachments"].clone(),
        context: queued_message.get("context").cloned(),
        created_by: queued_message["createdBy"].clone(),
        creation_source: queued_message["creationSource"].clone(),
        model_selection,
        sender: sender_fields(&queued_message),
        notice: None,
    };
    let (steer_events, effects) =
        steer_into_run(connection, &input, target_run_id, false, live_sessions)?;
    events.extend(steer_events);
    Ok((events, effects))
}

/// `stopRunForQueuedCommand`: the promoted run goes first, the rest follow, and the target stops.
#[allow(clippy::too_many_arguments)]
pub(super) fn stop_for_queued_command(
    connection: &Connection,
    command_id: &str,
    thread_id: &str,
    queued_run_id: &str,
    target_run_id: Option<&str>,
    reason: &str,
    now: &str,
    events: &mut Vec<Event>,
    effects: &mut Vec<Effect>,
) -> Result<(), Refusal> {
    let others = mutations::queued_in_delivery_order(connection, thread_id)?
        .into_iter()
        .filter(|(run, automatic)| !automatic && str_field(run, "id") != Some(queued_run_id));
    for (index, (run, _)) in others.enumerate() {
        let position = i64::try_from(index + 2).unwrap_or(i64::MAX);
        if run["queuePosition"].as_i64() == Some(position) {
            continue;
        }
        let mut moved = run.clone();
        moved["queuePosition"] = json!(position);
        events.push(
            Event::new(thread_id, "run.updated", now, moved)
                .run(str_field(&run, "id"))
                .node(str_field(&run, "rootNodeId"))
                .instance(str_field(&run, "providerInstanceId")),
        );
    }
    let Some(target_run_id) = target_run_id else {
        return Ok(());
    };
    // A failed interrupt leaves the queued command waiting for the turn to end.
    if let Ok(mut plan) = commands::decide_interrupt(
        connection,
        command_id,
        thread_id,
        Some(target_run_id),
        Some(reason),
        None,
        false,
    ) {
        plan.effects
            .retain(|effect| effect.request["type"] != json!("delegated-tasks.stop"));
        events.extend(plan.events);
        effects.extend(plan.effects);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A finished delegated task joins the turn its parent is on, except where steering would
    /// interrupt the turn's tools or the parent only wants the result once it settles.
    #[test]
    fn a_finished_task_joins_the_running_turn() {
        let joins = |wake: &str, interrupts_tools: bool| {
            let connection = Connection::open_in_memory().unwrap();
            let run = json!({"id": "run", "threadId": "thread", "status": "running",
                "activeAttemptId": "attempt", "providerThreadId": "pt", "userMessageId": "m"});
            let turn = json!({"id": "turn", "status": "running"});
            let task = json!({"id": "task", "completionWake": wake});
            let thread = json!({"id": "pt", "providerSessionId": "session"});
            let session = json!({"id": "session", "capabilities": {"turns": {
                "supportsActiveSteering": true, "activeSteeringInterruptsTools": interrupts_tools}}});
            connection
                .execute_batch(&format!(
                    "CREATE TABLE orchestration_v2_projection_runs (thread_id, ordinal, payload_json);
                     CREATE TABLE orchestration_v2_projection_provider_turns (thread_id, run_attempt_id, status, ordinal, payload_json);
                     CREATE TABLE orchestration_v2_projection_subagents (thread_id, subagent_id, started_at, payload_json);
                     CREATE TABLE orchestration_v2_projection_provider_threads (provider_thread_id, payload_json);
                     CREATE TABLE orchestration_v2_projection_provider_sessions (provider_session_id, payload_json);
                     CREATE TABLE orchestration_v2_projection_messages (message_id, payload_json);
                     CREATE TABLE orchestration_v2_projection_turn_items (thread_id, run_id, type, status);
                     INSERT INTO orchestration_v2_projection_runs VALUES ('thread', 1, '{run}');
                     INSERT INTO orchestration_v2_projection_provider_turns VALUES ('thread', 'attempt', 'running', 1, '{turn}');
                     INSERT INTO orchestration_v2_projection_subagents VALUES ('thread', 'task', NULL, '{task}');
                     INSERT INTO orchestration_v2_projection_provider_threads VALUES ('pt', '{thread}');
                     INSERT INTO orchestration_v2_projection_provider_sessions VALUES ('session', '{session}');"
                ))
                .unwrap();
            let mut command = MessageDispatch::new("thread", "Delegated task finished");
            let completion = json!({"parentRunId": "run", "generation": 1, "taskIds": ["task"]});
            command
                .extra
                .insert("delegatedCompletion".into(), completion);
            let live = LiveSessions {
                ids: vec!["session".into()],
                ..LiveSessions::default()
            };
            wake_target(&connection, &command, &live).ok().unwrap()
        };
        assert_eq!(joins("always", false).as_deref(), Some("run"));
        assert_eq!(joins("always", true), None);
        assert_eq!(joins("settled_only", false), None);
    }
}
