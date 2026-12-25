//! The first message on a fork (`dispatchMessage` with a pending fork transfer): the run either
//! forks the source's native conversation at turn start (`native_fork`) or carries the source's
//! history as a full summary handoff (`portable_context`), as `decideForkExecution` picks.

use std::collections::HashSet;

use rusqlite::{Connection, OptionalExtension};
use serde_json::{Map, Value, json};
use t3_protocol::commands::MessageDispatch;

use super::commands::{
    RunIds, RunStart, canonical_provider_thread, dispatch_preamble, enum_text, json_error,
    next_run_ordinal, project_root,
};
use super::engine::{Plan, Refusal};
use super::handoff::{self, ProviderHandoff};
use super::handoff_turn::{self, Records};
use super::sink::{Effect, Event};
use super::{ids, parse_payload, str_field};

fn sql(error: rusqlite::Error) -> Refusal {
    Refusal(error.to_string())
}

fn payloads(connection: &Connection, query: &str, key: &str) -> Result<Vec<Value>, Refusal> {
    let mut statement = connection.prepare(query).map_err(sql)?;
    let rows = statement
        .query_map([key], |row| row.get::<_, String>(0))
        .map_err(sql)?;
    Ok(rows
        .filter_map(|row| row.ok().and_then(|text| parse_payload(&text).ok()))
        .collect())
}

/// `pendingForkTransferForThread`.
pub fn pending_fork_transfer(
    connection: &Connection,
    thread_id: &str,
) -> Result<Option<Value>, Refusal> {
    Ok(payloads(
        connection,
        "SELECT payload_json FROM orchestration_v2_projection_context_transfers
         WHERE target_thread_id = ?1 ORDER BY rowid ASC",
        thread_id,
    )?
    .into_iter()
    .find(|transfer| {
        str_field(transfer, "type") == Some("fork")
            && str_field(transfer, "targetThreadId") == Some(thread_id)
            && str_field(transfer, "status") == Some("pending")
    }))
}

/// The source records a fork reads (`getThreadRecords(source, [runs, attempts, providerThreads,
/// providerTurns, providerSessions])`).
pub struct Source {
    pub thread: Value,
    pub runs: Vec<Value>,
    pub attempts: Vec<Value>,
    pub provider_threads: Vec<Value>,
    pub provider_turns: Vec<Value>,
    pub provider_sessions: Vec<Value>,
}

impl Source {
    pub fn load(connection: &Connection, thread_id: &str) -> Result<Self, Refusal> {
        Ok(Self {
            thread: super::mutations::load_thread(connection, thread_id)?,
            runs: payloads(
                connection,
                "SELECT payload_json FROM orchestration_v2_projection_runs WHERE thread_id = ?1
                 ORDER BY ordinal",
                thread_id,
            )?,
            attempts: payloads(
                connection,
                "SELECT payload_json FROM orchestration_v2_projection_run_attempts
                 WHERE thread_id = ?1 ORDER BY rowid",
                thread_id,
            )?,
            provider_threads: payloads(
                connection,
                "SELECT payload_json FROM orchestration_v2_projection_provider_threads
                 WHERE thread_id = ?1 ORDER BY rowid",
                thread_id,
            )?,
            provider_turns: payloads(
                connection,
                "SELECT payload_json FROM orchestration_v2_projection_provider_turns
                 WHERE thread_id = ?1 ORDER BY ordinal",
                thread_id,
            )?,
            provider_sessions: payloads(
                connection,
                "SELECT s.payload_json FROM orchestration_v2_projection_provider_sessions s
                 JOIN orchestration_v2_projection_provider_session_bindings b
                   ON b.provider_session_id = s.provider_session_id
                 WHERE b.thread_id = ?1 ORDER BY s.provider_session_id",
                thread_id,
            )?,
        })
    }

    pub fn run(&self, id: &str) -> Option<&Value> {
        self.runs
            .iter()
            .find(|run| str_field(run, "id") == Some(id))
    }

    /// `providerThreadForRun`.
    pub fn provider_thread_for(&self, run: &Value) -> Option<&Value> {
        let id = str_field(run, "providerThreadId")?;
        self.provider_threads
            .iter()
            .find(|thread| str_field(thread, "id") == Some(id))
    }

    /// `latestProviderTurnForAttempt(...)?.id ?? attempt.providerTurnId`.
    pub fn provider_turn_id_for(&self, run: &Value) -> Option<String> {
        let attempt_id = str_field(run, "activeAttemptId")?;
        latest_provider_turn_for_attempt(&self.provider_turns, attempt_id)
            .and_then(|turn| str_field(turn, "id"))
            .or_else(|| {
                self.attempts
                    .iter()
                    .find(|attempt| str_field(attempt, "id") == Some(attempt_id))
                    .and_then(|attempt| str_field(attempt, "providerTurnId"))
            })
            .map(str::to_owned)
    }
}

/// `latestProviderTurnForAttempt`: the attempt's newest provider turn.
pub fn latest_provider_turn_for_attempt<'a>(
    turns: &'a [Value],
    attempt_id: &str,
) -> Option<&'a Value> {
    turns
        .iter()
        .filter(|turn| str_field(turn, "runAttemptId") == Some(attempt_id))
        .max_by_key(|turn| turn["ordinal"].as_i64().unwrap_or(0))
}

fn is_active_run(run: &Value) -> bool {
    matches!(
        str_field(run, "status"),
        Some("preparing" | "starting" | "running" | "waiting")
    )
}

fn flag(capabilities: &Value, group: &str, key: &str) -> bool {
    capabilities[group][key] == json!(true)
}

/// `canForkBusySourceNatively`.
pub fn can_fork_busy_source_natively(capabilities: &Value, has_native_turn_boundary: bool) -> bool {
    flag(capabilities, "threads", "canForkWhileSourceRunning")
        && (has_native_turn_boundary || !flag(capabilities, "turns", "exposesNativeTurnId"))
}

/// The adapter capabilities a driver reports before any session negotiates its own.
pub fn driver_capabilities(driver: &str, instance_id: &str) -> Option<Value> {
    match driver {
        "codex" => Some(crate::provider::codex::capabilities()),
        "claudeAgent" => Some(crate::provider::claude::capabilities()),
        "opencode" => Some(crate::provider::opencode1_server::capabilities(instance_id)),
        "fx" | "kiro" | "acpRegistry" | "antigravity" => {
            Some(crate::provider::acp_flavor::declared(driver))
        }
        "pi" => Some(crate::provider::pi::capabilities()),
        _ => None,
    }
}

/// `ensureContextHandoff` for a `full_thread_summary`.
fn ensure_full_handoff(capabilities: &Value) -> Result<(), Refusal> {
    if !flag(capabilities, "context", "canConsumeHandoffSummaries") {
        return Err(Refusal(
            "providerInstanceId cannot consume handoff summaries".into(),
        ));
    }
    if !flag(capabilities, "context", "acceptsSyntheticUserContext") {
        return Err(Refusal(
            "providerInstanceId cannot receive synthetic user context".into(),
        ));
    }
    if !flag(capabilities, "context", "supportsFullThreadHandoff") {
        return Err(Refusal(
            "providerInstanceId does not support full-thread handoff".into(),
        ));
    }
    Ok(())
}

/// `getForkSourceRunIds`: the source runs the fork inherits.
fn fork_source_run_ids(connection: &Connection, thread_id: &str) -> Result<Vec<String>, Refusal> {
    let json: Option<String> = connection
        .query_row(
            "SELECT COALESCE(fork.fork_run_ids_json, (
               SELECT json_group_array(run.run_id) FROM orchestration_v2_projection_runs AS run
               WHERE run.thread_id = json_extract(fork.payload_json, '$.forkedFrom.threadId')
                 AND run.ordinal <= (SELECT ordinal FROM orchestration_v2_projection_runs
                   WHERE run_id = json_extract(fork.payload_json, '$.forkedFrom.runId'))
                 AND NOT COALESCE(run.status = 'rolled_back'
                   AND julianday(run.completed_at) < julianday(fork.created_at), 0)))
             FROM orchestration_v2_projection_threads AS fork WHERE fork.thread_id = ?1",
            [thread_id],
            |row| row.get::<_, Option<String>>(0),
        )
        .optional()
        .map_err(sql)?
        .flatten();
    Ok(json
        .and_then(|json| serde_json::from_str(&json).ok())
        .unwrap_or_default())
}

pub(crate) fn turn_items_of_runs(
    connection: &Connection,
    thread_id: &str,
    run_ids: &[String],
    include_unattached: bool,
) -> Result<Vec<Value>, Refusal> {
    let mut statement = connection
        .prepare(
            "SELECT payload_json FROM orchestration_v2_projection_turn_items
             WHERE thread_id = ?1 AND (run_id IN (SELECT value FROM json_each(?2))
               OR (?3 AND run_id IS NULL))
             ORDER BY ordinal ASC, turn_item_id ASC",
        )
        .map_err(sql)?;
    let rows = statement
        .query_map(
            rusqlite::params![thread_id, json!(run_ids).to_string(), include_unattached],
            |row| row.get::<_, String>(0),
        )
        .map_err(sql)?;
    Ok(rows
        .filter_map(|row| row.ok().and_then(|text| parse_payload(&text).ok()))
        .collect())
}

/// `readOwnHistoryItems`: visible rows of `source`'s own runs through `through_ordinal`, since
/// its latest `/clear` boundary, and whether that boundary cut the history.
fn own_history_items(
    connection: &Connection,
    source_id: &str,
    source_attempts: &[Value],
    source_runs: &[Value],
    through_ordinal: i64,
    fork: &Value,
) -> Result<(Vec<Value>, bool), Refusal> {
    let side_chat = fork["lineage"]["sideChat"] == json!(true);
    let inherited: Option<HashSet<String>> = if side_chat {
        None
    } else {
        Some(
            fork_source_run_ids(connection, str_field(fork, "id").unwrap_or_default())?
                .into_iter()
                .collect(),
        )
    };
    let through: Vec<Value> = source_runs
        .iter()
        .filter(|run| {
            run["ordinal"].as_i64().unwrap_or(0) <= through_ordinal
                && inherited
                    .as_ref()
                    .is_none_or(|ids| str_field(run, "id").is_some_and(|id| ids.contains(id)))
        })
        .map(|run| {
            let mut run = run.clone();
            if str_field(&run, "status") == Some("rolled_back") && inherited.is_some() {
                run["status"] = json!(if run["startedAt"].is_null() {
                    "cancelled"
                } else {
                    "completed"
                });
            }
            run
        })
        .collect();
    let source_thread = super::mutations::load_thread(connection, source_id)?;
    let run_ids: Vec<String> = through
        .iter()
        .filter_map(|run| str_field(run, "id").map(str::to_owned))
        .collect();
    let items = turn_items_of_runs(
        connection,
        source_id,
        &run_ids,
        str_field(&source_thread, "historyOrigin") == Some("v1_import"),
    )?;
    let mut records = Records::load(connection, source_id).map_err(sql)?;
    records.runs = through.clone();
    let boundary = records.context_boundary();
    let bounded: Vec<Value> = if boundary == 0 {
        items
    } else {
        let kept: HashSet<&str> = through
            .iter()
            .filter(|run| run["ordinal"].as_i64().unwrap_or(0) >= boundary)
            .filter_map(|run| str_field(run, "id"))
            .collect();
        items
            .into_iter()
            .filter(|item| str_field(item, "runId").is_some_and(|id| kept.contains(id)))
            .collect()
    };
    let visible = super::thread::visible_items(&through, source_attempts, &bounded);
    Ok((visible, boundary > 0))
}

/// `readInheritedHandoffItems`: the history `thread` shows from its fork ancestors, oldest first.
pub(crate) fn inherited_history_items(
    connection: &Connection,
    thread: &Value,
) -> Result<Vec<Value>, Refusal> {
    let mut segments: Vec<Vec<Value>> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    seen.insert(str_field(thread, "id").unwrap_or_default().to_owned());
    let mut current = thread.clone();
    while str_field(&current["forkedFrom"], "type") == Some("run")
        && current["lineage"]["sideChat"] != json!(true)
    {
        let Some(source_id) = str_field(&current["forkedFrom"], "threadId").map(str::to_owned)
        else {
            break;
        };
        if seen.contains(&source_id) {
            break;
        }
        seen.insert(source_id.clone());
        let run_id = str_field(&current["forkedFrom"], "runId").unwrap_or_default();
        let Ok(source) = Source::load(connection, &source_id) else {
            break;
        };
        let Some(fork_run) = source.run(run_id) else {
            break;
        };
        let (items, cleared) = own_history_items(
            connection,
            &source_id,
            &source.attempts,
            &source.runs,
            fork_run["ordinal"].as_i64().unwrap_or(0),
            &current,
        )?;
        segments.insert(0, items);
        if cleared {
            break;
        }
        current = source.thread;
    }
    Ok(segments.into_iter().flatten().collect())
}

/// `readForkHistoryItems`: what a portable fork from `through_run` of `source` carries.
pub fn fork_history_items(
    connection: &Connection,
    source: &Source,
    through_run: &Value,
    fork: &Value,
) -> Result<Vec<Value>, Refusal> {
    let source_id = str_field(&source.thread, "id").unwrap_or_default();
    let (own, cleared) = own_history_items(
        connection,
        source_id,
        &source.attempts,
        &source.runs,
        through_run["ordinal"].as_i64().unwrap_or(0),
        fork,
    )?;
    if cleared {
        return Ok(own);
    }
    let mut items = inherited_history_items(connection, &source.thread)?;
    items.extend(own);
    Ok(items)
}

/// `visibleDeltaRunOrdinals`.
pub fn visible_delta_run_ordinals(runs: &[Value], items: &[Value]) -> (i64, i64) {
    let mut from = i64::MAX;
    let mut to = i64::MIN;
    for item in items {
        let Some(run_id) = str_field(item, "runId") else {
            continue;
        };
        let Some(ordinal) = runs
            .iter()
            .find(|run| str_field(run, "id") == Some(run_id))
            .and_then(|run| run["ordinal"].as_i64())
        else {
            continue;
        };
        from = from.min(ordinal);
        to = to.max(ordinal);
    }
    if from == i64::MAX { (1, 1) } else { (from, to) }
}

/// How the fork's first run gets the source's conversation.
#[derive(PartialEq, Eq)]
enum Execution {
    Native,
    Portable,
}

/// `dispatchMessage` for a thread whose fork transfer is still pending. A side chat also gets a
/// framing note with the parent's activity since its starting point (`prepareSideChatContext`).
#[allow(clippy::too_many_lines)]
pub fn decide_fork_dispatch(
    connection: &Connection,
    command: &MessageDispatch,
    thread: &Value,
    transfer: &Value,
    settings: &Map<String, Value>,
) -> Result<Plan, Refusal> {
    let thread_id = command.thread_id.as_str();
    let transfer_id = str_field(transfer, "id").unwrap_or_default();
    let selection = command
        .model_selection
        .as_ref()
        .map(serde_json::to_value)
        .transpose()
        .map_err(json_error)?
        .unwrap_or_else(|| super::or_null(thread, "modelSelection"));
    let instance = str_field(&selection, "instanceId")
        .unwrap_or_default()
        .to_owned();
    let source_id = str_field(transfer, "sourceThreadId").unwrap_or_default();
    let source = Source::load(connection, source_id)?;
    let side_chat = thread["lineage"]["sideChat"] == json!(true);
    // Opened during the parent's first turn: the digest is the whole context.
    let without_source = side_chat && str_field(&transfer["sourcePoint"], "runId").is_none();
    let source_run = str_field(&transfer["sourcePoint"], "runId")
        .and_then(|id| source.run(id))
        .cloned();
    let source_provider_thread = source_run
        .as_ref()
        .and_then(|run| source.provider_thread_for(run))
        .cloned();
    if !without_source && (source_run.is_none() || source_provider_thread.is_none()) {
        return Err(Refusal(format!(
            "Pending fork transfer {transfer_id} has no resolvable source provider thread."
        )));
    }
    if transfer["sourceProviderInstanceId"].is_null() {
        return Err(Refusal(format!(
            "Pending fork transfer {transfer_id} has no source provider."
        )));
    }
    let source_provider_turn_id = source_run
        .as_ref()
        .and_then(|run| source.provider_turn_id_for(run));
    let driver = super::commands::instance_driver(settings, &instance);
    let ordinal = next_run_ordinal(connection, thread_id)?;
    let now = crate::time::now_iso();
    let run_id = ids::run(thread_id, ordinal);
    let session_id = crate::provider::session_id_for(&driver, &instance, thread_id);
    let capabilities = driver_capabilities(&driver, &instance).unwrap_or(Value::Null);
    let source_ordinal = source_run
        .as_ref()
        .map_or(i64::MIN, |run| run["ordinal"].as_i64().unwrap_or(0));
    let after_fork: Vec<&Value> = source
        .runs
        .iter()
        .filter(|run| run["ordinal"].as_i64().unwrap_or(0) > source_ordinal)
        .collect();
    let source_provider_turn = source_provider_turn_id.as_deref().and_then(|id| {
        source
            .provider_turns
            .iter()
            .find(|turn| str_field(turn, "id") == Some(id))
    });
    let rolled_back: HashSet<&str> = after_fork
        .iter()
        .filter(|run| str_field(run, "status") == Some("rolled_back"))
        .filter_map(|run| str_field(run, "id"))
        .collect();
    let from_specific_turn = match source_provider_turn {
        None => !after_fork.is_empty(),
        Some(boundary) => source.provider_turns.iter().any(|turn| {
            turn["providerThreadId"] == boundary["providerThreadId"]
                && turn["ordinal"].as_i64().unwrap_or(0) > boundary["ordinal"].as_i64().unwrap_or(0)
                && !source.attempts.iter().any(|attempt| {
                    attempt["id"] == turn["runAttemptId"]
                        && str_field(attempt, "runId").is_some_and(|id| rolled_back.contains(id))
                })
        }),
    };
    // Agents can advertise native forks only when a session negotiates them.
    let fork_capabilities = source
        .provider_sessions
        .iter()
        .find(|session| {
            source_provider_thread
                .as_ref()
                .is_some_and(|thread| session["id"] == thread["providerSessionId"])
                && str_field(session, "providerInstanceId") == Some(instance.as_str())
        })
        .and_then(|session| session.get("capabilities").filter(|c| c.is_object()))
        .cloned()
        .unwrap_or_else(|| capabilities.clone());
    let lost_history = !flag(
        &fork_capabilities,
        "checkpointing",
        "providerCanRollbackConversation",
    ) && !rolled_back.is_empty();
    let has_native_turn_boundary =
        source_provider_turn.is_some_and(|turn| !turn["nativeTurnRef"].is_null());
    let source_busy = after_fork.iter().any(|run| is_active_run(run));
    let has_source = source_run.is_some() && source_provider_thread.is_some();
    let no_source = Value::Null;
    let source_run = source_run.as_ref().unwrap_or(&no_source);
    let source_provider_thread = source_provider_thread.as_ref().unwrap_or(&no_source);
    let native = has_source && matches!(
        str_field(source_run, "status"),
        Some("completed" | "waiting")
    ) && str_field(transfer, "sourceProviderInstanceId") == Some(instance.as_str())
        && str_field(&source_provider_thread["nativeThreadRef"], "strength") == Some("strong")
        && !lost_history
        && (!source_busy
            || can_fork_busy_source_natively(&fork_capabilities, has_native_turn_boundary))
        && flag(&fork_capabilities, "threads", "canForkThread")
        && (!from_specific_turn || flag(&fork_capabilities, "threads", "canForkFromTurn"))
        && fork_capabilities["identity"]["nativeThreadIds"] == "strong"
        // Only these adapters fork a native conversation at turn start in this server.
        && matches!(
            driver.as_str(),
            "codex" | "claudeAgent" | "opencode" | "fx" | "kiro" | "acpRegistry" | "pi" | "antigravity"
        );
    let execution = if !has_source {
        None
    } else if native {
        Some(Execution::Native)
    } else {
        ensure_full_handoff(&fork_capabilities)?;
        Some(Execution::Portable)
    };
    let provider_thread_id = ids::pending_provider_thread(&driver, &run_id);
    let mut forked_from = Value::Null;
    if execution == Some(Execution::Native) {
        forked_from = json!({"providerThreadId": source_provider_thread["id"]});
        if let Some(turn) = &source_provider_turn_id {
            forked_from["providerTurnId"] = json!(turn);
        }
    }
    let portable = if execution == Some(Execution::Portable) {
        let items = fork_history_items(connection, &source, source_run, thread)?;
        let covered = visible_delta_run_ordinals(&source.runs, &items);
        let from_instance = str_field(source_run, "providerInstanceId").unwrap_or_default();
        Some(handoff::prepare_provider_handoff(
            &ProviderHandoff {
                id: handoff_turn::handoff_id(thread_id, from_instance, &instance),
                thread_id,
                source_thread_id: Some(source_id),
                target_run_id: &run_id,
                transfer_id: json!(transfer_id),
                from_provider_thread_ids: vec![
                    str_field(source_provider_thread, "id")
                        .unwrap_or_default()
                        .to_owned(),
                ],
                to_provider_thread_id: &provider_thread_id,
                covered,
                strategy: "full_thread_summary",
                created_at: &now,
            },
            &items,
            &source.runs,
        ))
    } else {
        None
    };
    let side_chat_handoff = if side_chat {
        // Queued messages have not reached the main thread yet.
        let run_ids: Vec<String> = after_fork
            .iter()
            .filter(|run| str_field(run, "status") != Some("queued"))
            .filter_map(|run| str_field(run, "id").map(str::to_owned))
            .collect();
        let unattached =
            !has_source && str_field(&source.thread, "historyOrigin") == Some("v1_import");
        // Inherited fork rows go first, so the cap truncates them first.
        let mut items = if without_source {
            inherited_history_items(connection, &source.thread)?
        } else {
            Vec::new()
        };
        if !run_ids.is_empty() || unattached {
            let rows = turn_items_of_runs(connection, source_id, &run_ids, unattached)?;
            items.extend(super::thread::visible_items(
                &source.runs,
                &source.attempts,
                &rows,
            ));
        }
        let covered = visible_delta_run_ordinals(&source.runs, &items);
        let from_instance = str_field(transfer, "sourceProviderInstanceId").unwrap_or(&instance);
        Some(json!({
            "id": handoff_turn::handoff_id(thread_id, from_instance, &instance),
            "transferId": transfer_id,
            "threadId": thread_id,
            "targetRunId": run_id,
            "fromProviderThreadIds": [],
            "toProviderThreadId": provider_thread_id,
            "coveredRunOrdinals": {"from": covered.0, "to": covered.1},
            "strategy": "manual_context",
            "status": "ready",
            "summaryMessageId": null,
            "summaryText": handoff::side_chat_context(source_id, &items),
            "createdByProviderInstanceId": null,
            "createdAt": now,
            "updatedAt": now,
        }))
    } else {
        None
    };
    let handoff_ids: Vec<Value> = [&portable, &side_chat_handoff]
        .into_iter()
        .flatten()
        .map(|handoff| handoff["id"].clone())
        .collect();
    // Without a source run, the side chat's digest is the fork's whole context.
    let portable_context = portable
        .as_ref()
        .or(side_chat_handoff.as_ref().filter(|_| without_source));
    let mut provider_thread = json!({
        "id": provider_thread_id,
        "driver": driver,
        "providerInstanceId": instance,
        "providerSessionId": session_id,
        "appThreadId": thread_id,
        "ownerNodeId": null,
        "nativeThreadRef": null,
        "nativeConversationHeadRef": null,
        "status": "active",
        "firstRunOrdinal": ordinal,
        "lastRunOrdinal": ordinal,
        "handoffIds": handoff_ids,
        "forkedFrom": forked_from,
        "createdAt": now,
        "updatedAt": now,
    });
    provider_thread = canonical_provider_thread(provider_thread);

    let creation_source = enum_text(&command.creation_source).unwrap_or_else(|| "web".into());
    let scope_id = ids::root_scope(thread_id);
    let start = RunStart {
        thread_id,
        instance_id: &instance,
        model_selection: &selection,
        provider_thread_id: &provider_thread_id,
        ordinal,
        message_id: &command.message_id,
        text: &command.text,
        attachments: serde_json::to_value(&command.attachments).map_err(json_error)?,
        creation_source: &creation_source,
        created_by: super::commands::message_actor(command),
        status: "starting",
        checkpoint_scope_id: Some(&scope_id),
        now: &now,
        context: command.extra.get("context").filter(|c| c.is_object()),
    };
    let RunIds { run, node } = start.ids();
    let cwd = match str_field(thread, "worktreePath") {
        Some(path) => path.to_owned(),
        None => project_root(
            connection,
            str_field(thread, "projectId").unwrap_or_default(),
        )?,
    };
    let (mut events, mut effects, visited) = dispatch_preamble(connection, thread, command, &now)?;
    events.extend(super::commands::released_queue(connection, command, &now)?);
    events.extend(super::switch::selection_event(&visited, &selection, &now));
    let tag = |event: Event| event.run(Some(&run)).instance(Some(&instance));
    let updated_transfer = |status: &str, resolution: Value, consumed: bool| {
        let mut payload = transfer.clone();
        payload["targetProviderInstanceId"] = json!(instance);
        payload["targetRunId"] = json!(run);
        payload["status"] = json!(status);
        payload["resolution"] = resolution;
        payload["error"] = Value::Null;
        payload["updatedAt"] = json!(now);
        if consumed {
            payload["consumedAt"] = json!(now);
        }
        tag(Event::new(
            thread_id,
            "context-transfer.updated",
            &now,
            payload,
        ))
    };
    if execution == Some(Execution::Native) {
        events.push(updated_transfer("pending", Value::Null, false));
    }
    if let Some(handoff) = portable_context {
        events.push(updated_transfer(
            "resolved_portable",
            json!({"strategy": "portable_context", "contextHandoffId": handoff["id"]}),
            false,
        ));
    }
    events.push(
        Event::new(
            thread_id,
            "provider-thread.updated",
            &now,
            provider_thread.clone(),
        )
        .instance(Some(&instance)),
    );
    for handoff in [&portable, &side_chat_handoff].into_iter().flatten() {
        events.push(tag(Event::new(
            thread_id,
            "context-handoff.updated",
            &now,
            handoff.clone(),
        )));
    }
    let mut run_events = start.events(None);
    if let Some(handoff) = &portable {
        run_events[0].payload["contextHandoffId"] = handoff["id"].clone();
    }
    events.extend(run_events);
    events.push(
        Event::new(
            thread_id,
            "checkpoint-scope.created",
            &now,
            json!({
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
            }),
        )
        .run(Some(&run))
        .node(Some(&node))
        .instance(Some(&instance)),
    );
    // A side chat's "Context from" divider already marks its copied context.
    if let Some(handoff) = portable.as_ref().filter(|_| !side_chat) {
        events.push(
            HandoffItem {
                thread_id,
                run: &run,
                node: &node,
                provider_thread_id: &provider_thread_id,
                ordinal: ordinal * 100 - 1,
                title: "Fork context",
                handoff,
                source_runs: &[source_run],
                instance: &instance,
                model: &selection["model"],
                now: &now,
            }
            .event(),
        );
    }
    let mut message_events = start.message_events();
    // Side chats do not show the parent's runs.
    if portable.is_none() && !side_chat {
        // `modelSwitchSince(projection, selection, sourceRun.modelSelection)`: the fork has no
        // runs of its own, so the source run's pick is the baseline.
        let from = &source_run["modelSelection"];
        if !from.is_null()
            && !super::switch::same_selection(from, &selection)
            && let Some(item) = message_events
                .iter_mut()
                .find(|event| event.kind == "turn-item.updated")
        {
            item.payload["modelSwitch"] = json!({"from": from, "to": selection});
        }
    }
    super::commands::stamp_user_message(&mut message_events, &command.extra, false);
    events.extend(message_events);
    if let Some(handoff) = portable_context {
        events.push(updated_transfer(
            "consumed",
            json!({"strategy": "portable_context", "contextHandoffId": handoff["id"]}),
            true,
        ));
    }
    effects.push(Effect {
        id: format!("effect:{}:provider-turn.start:{run}", command.command_id),
        command_id: command.command_id.clone(),
        thread_id: thread_id.to_owned(),
        request: json!({"type": "provider-turn.start", "runId": run}),
    });
    Ok(Plan { events, effects })
}

/// `pendingMergeBackTransfersForThread`.
pub fn pending_merge_backs(
    connection: &Connection,
    thread_id: &str,
) -> Result<Vec<Value>, Refusal> {
    Ok(payloads(
        connection,
        "SELECT payload_json FROM orchestration_v2_projection_context_transfers
         WHERE target_thread_id = ?1 ORDER BY rowid ASC",
        thread_id,
    )?
    .into_iter()
    .filter(|transfer| {
        str_field(transfer, "type") == Some("merge_back")
            && str_field(transfer, "targetThreadId") == Some(thread_id)
            && str_field(transfer, "status") == Some("pending")
    })
    .collect())
}

/// Merge-backs from more than one fork cannot be consumed by one run.
pub fn refuse_mixed_merge_backs(thread_id: &str, pending: &[Value]) -> Result<(), Refusal> {
    let sources: HashSet<&str> = pending
        .iter()
        .filter_map(|transfer| str_field(transfer, "sourceThreadId"))
        .collect();
    if sources.len() > 1 {
        return Err(Refusal(format!(
            "Thread {thread_id} has pending merge-back transfers from multiple forks."
        )));
    }
    Ok(())
}

/// A merge-back the run consumes: its fork's rows as a `fork_delta_summary` handoff.
pub struct MergeBack {
    pub transfer: Value,
    /// Older pending merge-backs from the same fork.
    pub superseded: Vec<Value>,
    pub source_run: Value,
    pub handoff: Value,
}

impl MergeBack {
    /// The merge-back's handoff, the transfers it supersedes and its own transfer, consumed by
    /// `run`.
    pub fn events(&self, thread_id: &str, run: &str, instance_id: &str, now: &str) -> Vec<Event> {
        let tag = |event: Event| event.run(Some(run)).instance(Some(instance_id));
        let mut events = vec![tag(Event::new(
            thread_id,
            "context-handoff.updated",
            now,
            self.handoff.clone(),
        ))];
        let merge_id = str_field(&self.transfer, "id").unwrap_or_default();
        for superseded in &self.superseded {
            let mut payload = superseded.clone();
            payload["status"] = json!("superseded");
            payload["error"] = json!(format!("Superseded by merge-back transfer {merge_id}."));
            payload["updatedAt"] = json!(now);
            events.push(tag(Event::new(
                thread_id,
                "context-transfer.updated",
                now,
                payload,
            )));
        }
        let mut payload = self.transfer.clone();
        payload["targetProviderInstanceId"] = json!(instance_id);
        payload["targetRunId"] = json!(run);
        payload["status"] = json!("consumed");
        payload["resolution"] = json!({
            "strategy": "fork_delta_context",
            "contextHandoffId": self.handoff["id"],
        });
        payload["error"] = Value::Null;
        payload["updatedAt"] = json!(now);
        payload["consumedAt"] = json!(now);
        events.push(tag(Event::new(
            thread_id,
            "context-transfer.updated",
            now,
            payload,
        )));
        events
    }
}

/// `ensureContextHandoff` for a `fork_delta_context`.
fn ensure_delta_handoff(capabilities: &Value) -> Result<(), Refusal> {
    if !flag(capabilities, "context", "canConsumeHandoffSummaries") {
        return Err(Refusal(
            "providerInstanceId cannot consume handoff summaries".into(),
        ));
    }
    if !flag(capabilities, "context", "acceptsSyntheticUserContext") {
        return Err(Refusal(
            "providerInstanceId cannot receive synthetic user context".into(),
        ));
    }
    if !flag(capabilities, "context", "supportsDeltaHandoff") {
        return Err(Refusal(
            "providerInstanceId does not support delta handoff".into(),
        ));
    }
    Ok(())
}

/// `dispatchMessage` with a pending merge-back: the latest transfer, resolved to a fork delta
/// handoff for run `run_id` on `provider_thread_id`.
#[allow(clippy::too_many_arguments)]
pub fn prepare_merge_back(
    connection: &Connection,
    thread_id: &str,
    pending: Vec<Value>,
    run_id: &str,
    provider_thread_id: &str,
    instance: &str,
    capabilities: &Value,
    now: &str,
) -> Result<Option<MergeBack>, Refusal> {
    let updated = |transfer: &Value| {
        str_field(transfer, "updatedAt")
            .and_then(crate::time::parse_iso)
            .unwrap_or(0)
    };
    let Some(latest) = pending
        .iter()
        .fold(None::<&Value>, |latest, transfer| match latest {
            Some(latest) if updated(transfer) < updated(latest) => Some(latest),
            _ => Some(transfer),
        })
    else {
        return Ok(None);
    };
    let transfer = latest.clone();
    let transfer_id = str_field(&transfer, "id").unwrap_or_default().to_owned();
    let superseded = pending
        .iter()
        .filter(|candidate| str_field(candidate, "id") != Some(transfer_id.as_str()))
        .cloned()
        .collect();
    let source_id = str_field(&transfer, "sourceThreadId").unwrap_or_default();
    let source = Source::load(connection, source_id)?;
    let Some(source_run) = str_field(&transfer["sourcePoint"], "runId")
        .and_then(|id| source.run(id))
        .cloned()
    else {
        return Err(Refusal(format!(
            "Pending merge-back transfer {transfer_id} has no resolvable source run."
        )));
    };
    let Some(source_provider_thread) = source.provider_thread_for(&source_run).cloned() else {
        return Err(Refusal(format!(
            "Pending merge-back transfer {transfer_id} has no resolvable source provider thread."
        )));
    };
    // Drivers whose capabilities only a live session reports are not checked here.
    if !capabilities.is_null() {
        ensure_delta_handoff(capabilities)?;
    }
    let through = source_run["ordinal"].as_i64().unwrap_or(0);
    let source_runs: Vec<Value> = source
        .runs
        .iter()
        .filter(|run| run["ordinal"].as_i64().unwrap_or(0) <= through)
        .cloned()
        .collect();
    let run_ids: Vec<String> = source_runs
        .iter()
        .filter_map(|run| str_field(run, "id").map(str::to_owned))
        .collect();
    let rows = turn_items_of_runs(connection, source_id, &run_ids, false)?;
    // `turnItemsSinceContextBoundary`: only rows from the fork's latest `/clear` on.
    let mut records = Records::load(connection, source_id).map_err(sql)?;
    records.runs = source_runs.clone();
    let boundary = records.context_boundary();
    let bounded: Vec<Value> = if boundary == 0 {
        rows
    } else {
        let kept: HashSet<&str> = source_runs
            .iter()
            .filter(|run| run["ordinal"].as_i64().unwrap_or(0) >= boundary)
            .filter_map(|run| str_field(run, "id"))
            .collect();
        rows.into_iter()
            .filter(|item| str_field(item, "runId").is_some_and(|id| kept.contains(id)))
            .collect()
    };
    let items = super::thread::visible_items(&source.runs, &source.attempts, &bounded);
    let from_instance = str_field(&source_run, "providerInstanceId").unwrap_or_default();
    let handoff = handoff::prepare_fork_delta(
        &handoff::ForkDelta {
            id: handoff_turn::handoff_id(thread_id, from_instance, instance),
            source_thread_id: source_id,
            target_thread_id: thread_id,
            target_run_id: run_id,
            transfer_id: &transfer_id,
            from_provider_thread_ids: vec![
                str_field(&source_provider_thread, "id")
                    .unwrap_or_default()
                    .to_owned(),
            ],
            to_provider_thread_id: provider_thread_id,
            covered: visible_delta_run_ordinals(&source.runs, &items),
            created_at: now,
        },
        &items,
    );
    Ok(Some(MergeBack {
        transfer,
        superseded,
        source_run,
        handoff,
    }))
}

/// The "handoff" row a run shows ahead of its prompt (`handoffTurnItem`).
pub struct HandoffItem<'a> {
    pub thread_id: &'a str,
    pub run: &'a str,
    pub node: &'a str,
    pub provider_thread_id: &'a str,
    pub ordinal: i64,
    pub title: &'a str,
    pub handoff: &'a Value,
    pub source_runs: &'a [&'a Value],
    pub instance: &'a str,
    pub model: &'a Value,
    pub now: &'a str,
}

impl HandoffItem<'_> {
    pub fn event(&self) -> Event {
        let signal = ids::enc(&format!(
            "context-handoff:{}",
            str_field(self.handoff, "id").unwrap_or_default()
        ));
        let mut instances: Vec<&Value> = Vec::new();
        let mut selections: Vec<&Value> = Vec::new();
        for run in self.source_runs {
            if !instances.contains(&&run["providerInstanceId"]) {
                instances.push(&run["providerInstanceId"]);
            }
            let same = |other: &&Value| {
                other["instanceId"] == run["modelSelection"]["instanceId"]
                    && other["model"] == run["modelSelection"]["model"]
            };
            match selections.iter().position(same) {
                Some(index) => selections[index] = &run["modelSelection"],
                None => selections.push(&run["modelSelection"]),
            }
        }
        Event::new(
            self.thread_id,
            "turn-item.updated",
            self.now,
            json!({
                "id": ids::run_signal_item(self.run, &signal),
                "threadId": self.thread_id,
                "runId": self.run,
                "nodeId": self.node,
                "providerThreadId": self.provider_thread_id,
                "providerTurnId": null,
                "nativeItemRef": null,
                "parentItemId": null,
                "ordinal": self.ordinal,
                "status": "completed",
                "title": self.title,
                "startedAt": self.now,
                "completedAt": self.now,
                "updatedAt": self.now,
                "type": "handoff",
                "contextHandoffId": self.handoff["id"],
                "fromProviderThreadIds": self.handoff["fromProviderThreadIds"],
                "toProviderThreadId": self.handoff["toProviderThreadId"],
                "fromProviderInstanceIds": instances,
                "toProviderInstanceId": self.instance,
                "fromModelSelections": selections,
                "toModel": self.model,
                "strategy": self.handoff["strategy"],
                "summary": self.handoff["summaryText"],
            }),
        )
        .run(Some(self.run))
        .node(Some(self.node))
        .instance(Some(self.instance))
    }
}
