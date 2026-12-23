//! A message that continues the thread on another provider instance (`dispatchMessage` with
//! `isProviderSwitch`): the target instance's own provider thread takes the run, handed what ran
//! since it last saw the thread (a full summary when it never did).

use rusqlite::Connection;
use serde_json::{Value, json};
use t3_protocol::commands::MessageDispatch;

use super::commands::{
    RunIds, RunStart, canonical_provider_thread, dispatch_preamble, enum_text, json_error,
    next_run_ordinal, project_root,
};
use super::engine::{Plan, Refusal};
use super::handoff::{self, ProviderHandoff};
use super::handoff_turn::{self, Records};
use super::sink::{Effect, Event};
use super::{ids, str_field};

fn sql(error: rusqlite::Error) -> Refusal {
    Refusal(error.to_string())
}

/// `modelSelectionsEqual`.
pub(crate) fn same_selection(left: &Value, right: &Value) -> bool {
    // A stable sort: readers use the first entry for an id, so same-id order counts.
    let options = |selection: &Value| {
        let mut options: Vec<(String, Value)> = selection["options"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|option| {
                let id = str_field(option, "id").unwrap_or_default().to_owned();
                (id, option["value"].clone())
            })
            .collect();
        options.sort_by(|a, b| a.0.cmp(&b.0));
        options
    };
    left["instanceId"] == right["instanceId"]
        && left["model"] == right["model"]
        && options(left) == options(right)
}

/// The thread event a message's own model pick records before its run.
pub fn selection_event(thread: &Value, selection: &Value, now: &str) -> Option<Event> {
    let instance = str_field(selection, "instanceId");
    let same_instance = str_field(thread, "providerInstanceId") == instance;
    if same_selection(&thread["modelSelection"], selection) && same_instance {
        return None;
    }
    let mut payload = thread.clone();
    payload["providerInstanceId"] = json!(instance);
    payload["modelSelection"] = selection.clone();
    payload["updatedAt"] = json!(now);
    let kind = if same_instance {
        "thread.model-selection-updated"
    } else {
        "thread.provider-switched"
    };
    Some(
        Event::new(
            str_field(thread, "id").unwrap_or_default(),
            kind,
            now,
            super::mutations::canonical_thread(payload),
        )
        .instance(instance),
    )
}

/// `isHandoffSourceRun`: a run that reached a provider and settled.
pub(super) fn is_handoff_source(run: &Value) -> bool {
    match str_field(run, "status") {
        Some("completed" | "failed" | "interrupted") => true,
        Some("cancelled") => !run["startedAt"].is_null(),
        _ => false,
    }
}

/// `lastDeliveredRunForProviderThread`.
pub(super) fn last_delivered_run<'a>(
    records: &'a Records,
    provider_thread_id: &str,
) -> Option<&'a Value> {
    let accepted: Vec<&str> = records
        .provider_turns
        .iter()
        .filter(|turn| turn["promptDropped"] != json!(true))
        .filter_map(|turn| str_field(turn, "runAttemptId"))
        .collect();
    records.runs.iter().rev().find(|run| {
        is_handoff_source(run)
            && str_field(run, "providerThreadId") == Some(provider_thread_id)
            && (str_field(run, "status") == Some("completed")
                || str_field(run, "activeAttemptId").is_some_and(|id| accepted.contains(&id)))
    })
}

pub(super) fn provider_threads(
    connection: &Connection,
    thread_id: &str,
) -> Result<Vec<Value>, Refusal> {
    let mut statement = connection
        .prepare(
            "SELECT payload_json FROM orchestration_v2_projection_provider_threads
             WHERE thread_id = ?1 ORDER BY rowid",
        )
        .map_err(sql)?;
    let rows = statement
        .query_map([thread_id], |row| row.get::<_, String>(0))
        .map_err(sql)?;
    Ok(rows
        .filter_map(|row| row.ok().and_then(|text| super::parse_payload(&text).ok()))
        .collect())
}

/// The instance's latest root provider thread in the thread, past its context boundary.
pub(super) fn latest_root_provider_thread(
    connection: &Connection,
    thread_id: &str,
    instance: &str,
) -> Result<Option<Value>, Refusal> {
    let boundary = Records::load(connection, thread_id)
        .map_err(sql)?
        .context_boundary();
    let candidates = provider_threads(connection, thread_id)?;
    Ok(target_provider_thread(
        &candidates,
        thread_id,
        instance,
        boundary,
    ))
}

/// `rootProviderThreadsForProvider(...)[0]`: the instance's latest root provider thread.
fn target_provider_thread(
    candidates: &[Value],
    thread_id: &str,
    instance: &str,
    boundary: i64,
) -> Option<Value> {
    let mut matching: Vec<&Value> = candidates
        .iter()
        .filter(|candidate| {
            str_field(candidate, "providerInstanceId") == Some(instance)
                && str_field(candidate, "appThreadId") == Some(thread_id)
                && candidate["ownerNodeId"].is_null()
                && !(boundary > 0
                    && candidate["firstRunOrdinal"]
                        .as_i64()
                        .is_none_or(|first| first < boundary))
        })
        .collect();
    matching.sort_by(|left, right| {
        right["lastRunOrdinal"]
            .as_i64()
            .unwrap_or(0)
            .cmp(&left["lastRunOrdinal"].as_i64().unwrap_or(0))
            .then_with(|| {
                super::date_ms(right, "updatedAt")
                    .unwrap_or(0)
                    .cmp(&super::date_ms(left, "updatedAt").unwrap_or(0))
            })
    });
    matching.first().map(|thread| (*thread).clone())
}

/// `dispatchMessage` for an idle thread whose message runs on another instance than the active
/// provider thread.
#[allow(clippy::too_many_lines)]
pub fn decide_switch_dispatch(
    connection: &Connection,
    command: &MessageDispatch,
    thread: &Value,
    selection: &Value,
    settings: &serde_json::Map<String, Value>,
    merge_backs: Vec<Value>,
) -> Result<Plan, Refusal> {
    let thread_id = command.thread_id.as_str();
    let instance = str_field(selection, "instanceId").unwrap_or_default();
    let driver = super::commands::instance_driver(settings, instance);
    let records = Records::load(connection, thread_id).map_err(sql)?;
    let ordinal = next_run_ordinal(connection, thread_id)?;
    let now = crate::time::now_iso();
    let run_id = ids::run(thread_id, ordinal);
    let boundary = records.context_boundary();
    let candidates = provider_threads(connection, thread_id)?;
    let target = target_provider_thread(&candidates, thread_id, instance, boundary);
    let session_id = target
        .as_ref()
        .and_then(|target| str_field(target, "providerSessionId"))
        .map_or_else(
            || crate::provider::session_id_for(&driver, instance, thread_id),
            str::to_owned,
        );
    let ensured = match &target {
        None => json!({
            "id": ids::pending_provider_thread(&driver, &run_id),
            "driver": driver,
            "providerInstanceId": instance,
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
        }),
        Some(target) => {
            let mut ensured = target.clone();
            ensured["providerInstanceId"] = json!(instance);
            ensured["providerSessionId"] = json!(session_id);
            ensured["updatedAt"] = json!(now);
            ensured
        }
    };
    let provider_thread_id = str_field(&ensured, "id").unwrap_or_default().to_owned();
    let latest_source = records.runs.iter().rev().find(|run| is_handoff_source(run));
    let target_last = target.as_ref().and_then(|target| {
        last_delivered_run(&records, str_field(target, "id").unwrap_or_default())
    });
    // A pending merge-back needs the whole thread beside it (`requiresFullProviderSwitchContext`).
    let full_context = !merge_backs.is_empty();
    let target_last_ordinal = target_last
        .filter(|_| !full_context)
        .and_then(|run| run["ordinal"].as_i64())
        .unwrap_or(0);
    let covered: Vec<&Value> = match latest_source {
        None => Vec::new(),
        Some(latest) => {
            let latest_ordinal = latest["ordinal"].as_i64().unwrap_or(0);
            records
                .runs
                .iter()
                .filter(|run| {
                    let ordinal = run["ordinal"].as_i64().unwrap_or(0);
                    is_handoff_source(run)
                        && ordinal >= boundary
                        && ordinal > target_last_ordinal
                        && ordinal <= latest_ordinal
                })
                .collect()
        }
    };
    let needs_full = ensured["nativeThreadRef"].is_null() || full_context;
    let strategy = if needs_full {
        "full_thread_summary"
    } else {
        "delta_since_target_last_seen"
    };
    let handoff = match (covered.first(), covered.last(), latest_source) {
        (Some(first), Some(last), Some(latest)) => {
            let run_ids: Vec<String> = covered
                .iter()
                .filter_map(|run| str_field(run, "id").map(str::to_owned))
                .collect();
            let items =
                handoff_turn::switch_history(connection, thread_id, &run_ids).map_err(sql)?;
            let mut from_threads: Vec<String> = Vec::new();
            for run in &covered {
                if let Some(id) = str_field(run, "providerThreadId")
                    && !from_threads.iter().any(|known| known == id)
                {
                    from_threads.push(id.to_owned());
                }
            }
            let from_instance = str_field(latest, "providerInstanceId").unwrap_or_default();
            let transfer = handoff_turn::transfer_id("provider_handoff", thread_id, thread_id);
            let prepared = handoff::prepare_provider_handoff(
                &ProviderHandoff {
                    id: handoff_turn::handoff_id(thread_id, from_instance, instance),
                    thread_id,
                    source_thread_id: None,
                    target_run_id: &run_id,
                    transfer_id: json!(transfer),
                    from_provider_thread_ids: from_threads,
                    to_provider_thread_id: &provider_thread_id,
                    covered: (
                        first["ordinal"].as_i64().unwrap_or(0),
                        last["ordinal"].as_i64().unwrap_or(0),
                    ),
                    strategy,
                    created_at: &now,
                },
                &items,
                &records.runs,
            );
            Some((prepared, transfer, latest))
        }
        _ => None,
    };
    let capabilities =
        super::fork_dispatch::driver_capabilities(&driver, instance).unwrap_or(Value::Null);
    let merge = super::fork_dispatch::prepare_merge_back(
        connection,
        thread_id,
        merge_backs,
        &run_id,
        &provider_thread_id,
        instance,
        &capabilities,
        &now,
    )?;
    let mut provider_thread = ensured.clone();
    if str_field(&provider_thread, "status") != Some("error") {
        provider_thread["status"] = json!("active");
    }
    if provider_thread["firstRunOrdinal"].is_null() {
        provider_thread["firstRunOrdinal"] = json!(ordinal);
    }
    provider_thread["lastRunOrdinal"] = json!(ordinal);
    if let Some((prepared, _, _)) = &handoff {
        let mut handoff_ids = provider_thread["handoffIds"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        handoff_ids.push(prepared["id"].clone());
        provider_thread["handoffIds"] = json!(handoff_ids);
    }
    provider_thread["updatedAt"] = json!(now);

    let creation_source = enum_text(&command.creation_source).unwrap_or_else(|| "web".into());
    let scope_id = ids::root_scope(thread_id);
    let start = RunStart {
        thread_id,
        instance_id: instance,
        model_selection: selection,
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
    events.extend(selection_event(&visited, selection, &now));
    let tag = |event: Event| event.run(Some(&run)).instance(Some(instance));
    events.push(
        Event::new(
            thread_id,
            "provider-thread.updated",
            &now,
            canonical_provider_thread(provider_thread.clone()),
        )
        .instance(Some(instance)),
    );
    if let Some((prepared, transfer, latest)) = &handoff {
        events.push(tag(Event::new(
            thread_id,
            "context-transfer.created",
            &now,
            json!({
                "id": transfer,
                "type": "provider_handoff",
                "sourceThreadId": thread_id,
                "targetThreadId": thread_id,
                "sourcePoint": handoff_source_point(&records, &candidates, thread_id, latest),
                "basePoint": target_last.map_or(Value::Null, |run| handoff_source_point(&records, &candidates, thread_id, run)),
                "sourceProviderInstanceId": latest["providerInstanceId"],
                "targetProviderInstanceId": instance,
                "targetRunId": run,
                "status": "consumed",
                "resolution": {
                    "strategy": if needs_full { "portable_context" } else { "delta_context" },
                    "contextHandoffId": prepared["id"],
                },
                "createdBy": command.created_by,
                "error": null,
                "createdAt": now,
                "updatedAt": now,
                "consumedAt": now,
            }),
        )));
        events.push(tag(Event::new(
            thread_id,
            "context-handoff.updated",
            &now,
            prepared.clone(),
        )));
    }
    if let Some(merge) = &merge {
        events.extend(merge.events(thread_id, &run, instance, &now));
    }
    let mut run_events = start.events(None);
    if let Some((prepared, _, _)) = &handoff {
        run_events[0].payload["contextHandoffId"] = prepared["id"].clone();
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
        .instance(Some(instance)),
    );
    if let Some((prepared, _, _)) = &handoff {
        let mut from_instances: Vec<Value> = Vec::new();
        let mut from_selections: Vec<(String, Value)> = Vec::new();
        for source in &covered {
            let source_instance = source["providerInstanceId"].clone();
            if !from_instances.contains(&source_instance) {
                from_instances.push(source_instance);
            }
            let selection = &source["modelSelection"];
            let key = format!(
                "{}\0{}",
                str_field(selection, "instanceId").unwrap_or_default(),
                str_field(selection, "model").unwrap_or_default()
            );
            match from_selections.iter_mut().find(|(known, _)| *known == key) {
                Some(entry) => entry.1 = selection.clone(),
                None => from_selections.push((key, selection.clone())),
            }
        }
        let signal = ids::enc(&format!(
            "context-handoff:{}",
            str_field(prepared, "id").unwrap_or_default()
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
                    "title": "Provider handoff",
                    "startedAt": now,
                    "completedAt": now,
                    "updatedAt": now,
                    "type": "handoff",
                    "contextHandoffId": prepared["id"],
                    "fromProviderThreadIds": prepared["fromProviderThreadIds"],
                    "toProviderThreadId": prepared["toProviderThreadId"],
                    "fromProviderInstanceIds": from_instances,
                    "toProviderInstanceId": instance,
                    "fromModelSelections": from_selections.into_iter().map(|(_, s)| s).collect::<Vec<_>>(),
                    "toModel": selection["model"],
                    "strategy": prepared["strategy"],
                    "summary": prepared["summaryText"],
                }),
            )
            .run(Some(&run))
            .node(Some(&node))
            .instance(Some(instance)),
        );
    }
    let mut message_events = start.message_events();
    super::commands::stamp_user_message(&mut message_events, &command.extra, false);
    events.extend(message_events);
    // The active provider's sessions still bound here were released by the switch command; a
    // message that switches by itself releases them now.
    let detail = "Provider or model selection changed.";
    for session in live_other_sessions(connection, thread_id, instance)? {
        let id = str_field(&session, "id").unwrap_or_default().to_owned();
        if id == session_id {
            continue;
        }
        events.push(
            Event::new(
                thread_id,
                "provider-session.detached",
                &now,
                json!({"providerSessionId": id, "detachedAt": now, "reason": detail}),
            )
            .driver(str_field(&session, "driver"))
            .instance(str_field(&session, "providerInstanceId")),
        );
        effects.push(Effect {
            id: format!("effect:{}:provider-session.detach:{id}", command.command_id),
            command_id: command.command_id.clone(),
            thread_id: thread_id.to_owned(),
            request: json!({"type": "provider-session.detach", "providerSessionId": id, "detail": detail}),
        });
    }
    effects.push(Effect {
        id: format!("effect:{}:provider-turn.start:{run}", command.command_id),
        command_id: command.command_id.clone(),
        thread_id: thread_id.to_owned(),
        request: json!({"type": "provider-turn.start", "runId": run}),
    });
    Ok(Plan { events, effects })
}

/// `contextSourcePointForRun`.
pub(super) fn handoff_source_point(
    records: &Records,
    provider_threads: &[Value],
    thread_id: &str,
    run: &Value,
) -> Value {
    let mut point = json!({"threadId": thread_id, "runId": run["id"]});
    if !run["checkpointId"].is_null() {
        point["checkpointId"] = run["checkpointId"].clone();
    }
    let provider_thread = provider_threads
        .iter()
        .find(|candidate| candidate["id"] == run["providerThreadId"]);
    if let Some(reference) = provider_thread
        .map(|thread| &thread["nativeThreadRef"])
        .filter(|reference| reference.is_object())
    {
        point["providerThreadRef"] = reference.clone();
    }
    let attempt = str_field(run, "activeAttemptId");
    let turn = records
        .provider_turns
        .iter()
        .filter(|turn| attempt.is_some() && str_field(turn, "runAttemptId") == attempt)
        .max_by_key(|turn| turn["ordinal"].as_i64().unwrap_or(0));
    if let Some(reference) = turn
        .map(|turn| &turn["nativeTurnRef"])
        .filter(|reference| reference.is_object())
    {
        point["providerTurnRef"] = reference.clone();
    }
    point
}

fn live_other_sessions(
    connection: &Connection,
    thread_id: &str,
    instance: &str,
) -> Result<Vec<Value>, Refusal> {
    let mut statement = connection
        .prepare(
            "SELECT s.payload_json FROM orchestration_v2_projection_provider_sessions s
             JOIN orchestration_v2_projection_provider_session_bindings b
               ON b.provider_session_id = s.provider_session_id
             WHERE b.thread_id = ?1 ORDER BY s.provider_session_id",
        )
        .map_err(sql)?;
    let rows = statement
        .query_map([thread_id], |row| row.get::<_, String>(0))
        .map_err(sql)?;
    Ok(rows
        .filter_map(|row| row.ok().and_then(|text| super::parse_payload(&text).ok()))
        .filter(|session| {
            !matches!(str_field(session, "status"), Some("stopped" | "error"))
                && str_field(session, "providerInstanceId") != Some(instance)
        })
        .collect())
}
