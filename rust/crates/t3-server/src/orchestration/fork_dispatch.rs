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
pub fn driver_capabilities(driver: &str) -> Option<Value> {
    match driver {
        "codex" => Some(crate::provider::codex::capabilities()),
        "claudeAgent" => Some(crate::provider::claude::capabilities()),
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

fn turn_items_of_runs(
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
fn inherited_history_items(connection: &Connection, thread: &Value) -> Result<Vec<Value>, Refusal> {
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

/// `dispatchMessage` for a thread whose fork transfer is still pending (not a side chat).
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
    let source_run = str_field(&transfer["sourcePoint"], "runId")
        .and_then(|id| source.run(id))
        .cloned();
    let source_provider_thread = source_run
        .as_ref()
        .and_then(|run| source.provider_thread_for(run))
        .cloned();
    let (Some(source_run), Some(source_provider_thread)) = (source_run, source_provider_thread)
    else {
        return Err(Refusal(format!(
            "Pending fork transfer {transfer_id} has no resolvable source provider thread."
        )));
    };
    if transfer["sourceProviderInstanceId"].is_null() {
        return Err(Refusal(format!(
            "Pending fork transfer {transfer_id} has no source provider."
        )));
    }
    let source_provider_turn_id = source.provider_turn_id_for(&source_run);
    let driver = super::commands::instance_driver(settings, &instance);
    let ordinal = next_run_ordinal(connection, thread_id)?;
    let now = crate::time::now_iso();
    let run_id = ids::run(thread_id, ordinal);
    let session_id = crate::provider::session_id_for(&driver, &instance, thread_id);
    let capabilities = driver_capabilities(&driver).unwrap_or(Value::Null);
    let source_ordinal = source_run["ordinal"].as_i64().unwrap_or(0);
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
            session["id"] == source_provider_thread["providerSessionId"]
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
    let native = matches!(
        str_field(&source_run, "status"),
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
        && matches!(driver.as_str(), "codex" | "claudeAgent");
    let execution = if native {
        Execution::Native
    } else {
        ensure_full_handoff(&fork_capabilities)?;
        Execution::Portable
    };
    let provider_thread_id = ids::pending_provider_thread(&driver, &run_id);
    let mut forked_from = Value::Null;
    if execution == Execution::Native {
        forked_from = json!({"providerThreadId": source_provider_thread["id"]});
        if let Some(turn) = &source_provider_turn_id {
            forked_from["providerTurnId"] = json!(turn);
        }
    }
    let portable = if execution == Execution::Portable {
        let items = fork_history_items(connection, &source, &source_run, thread)?;
        let covered = visible_delta_run_ordinals(&source.runs, &items);
        let from_instance = str_field(&source_run, "providerInstanceId").unwrap_or_default();
        Some(handoff::prepare_provider_handoff(
            &ProviderHandoff {
                id: handoff_turn::handoff_id(thread_id, from_instance, &instance),
                thread_id,
                source_thread_id: Some(source_id),
                target_run_id: &run_id,
                transfer_id: json!(transfer_id),
                from_provider_thread_ids: vec![
                    str_field(&source_provider_thread, "id")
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
        "handoffIds": portable.as_ref().map_or_else(|| json!([]), |h| json!([h["id"]])),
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
    match &portable {
        None => events.push(updated_transfer("pending", Value::Null, false)),
        Some(handoff) => events.push(updated_transfer(
            "resolved_portable",
            json!({"strategy": "portable_context", "contextHandoffId": handoff["id"]}),
            false,
        )),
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
    if let Some(handoff) = &portable {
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
    if let Some(handoff) = &portable {
        let signal = ids::enc(&format!(
            "context-handoff:{}",
            str_field(handoff, "id").unwrap_or_default()
        ));
        events.push(
            Event::new(
                thread_id,
                "turn-item.updated",
                &now,
                json!({
                    "id": ids::run_signal_item(&run, &signal),
                    "threadId": thread_id,
                    "runId": run,
                    "nodeId": node,
                    "providerThreadId": provider_thread_id,
                    "providerTurnId": null,
                    "nativeItemRef": null,
                    "parentItemId": null,
                    "ordinal": ordinal * 100 - 1,
                    "status": "completed",
                    "title": "Fork context",
                    "startedAt": now,
                    "completedAt": now,
                    "updatedAt": now,
                    "type": "handoff",
                    "contextHandoffId": handoff["id"],
                    "fromProviderThreadIds": handoff["fromProviderThreadIds"],
                    "toProviderThreadId": handoff["toProviderThreadId"],
                    "fromProviderInstanceIds": [source_run["providerInstanceId"]],
                    "toProviderInstanceId": instance,
                    "fromModelSelections": [source_run["modelSelection"]],
                    "toModel": selection["model"],
                    "strategy": handoff["strategy"],
                    "summary": handoff["summaryText"],
                }),
            )
            .run(Some(&run))
            .node(Some(&node))
            .instance(Some(&instance)),
        );
    }
    let mut message_events = start.message_events();
    if portable.is_none() {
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
    events.extend(message_events);
    if let Some(handoff) = &portable {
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
