//! `startNextQueuedRun` (`Orchestrator.ts`): once the thread is idle, the next unheld queued run
//! starts. A run queued for another provider instance (or one that follows a picker that moved
//! while it waited) switches the thread, releases the replaced sessions (`ProviderSwitchService`)
//! and hands the target what ran since it last saw the thread.

use rusqlite::Connection;
use serde_json::{Map, Value, json};

use super::commands::{
    FRESH_CONTEXT_DETACH_REASON, active_or_capturing_run, canonical_provider_thread, canonical_run,
    canonical_user_item, instance_driver, next_run_ordinal, project_root, queued_runs,
};
use super::engine::{Refusal, require};
use super::handoff::{self, ProviderHandoff};
use super::handoff_turn::{self, Records};
use super::queue_hold::{self, Hold, Trigger};
use super::sink::{Effect, Event, read_payload};
use super::switch::{
    handoff_source_point, is_handoff_source, last_delivered_run, provider_threads, same_selection,
};
use super::{ids, str_field};
use crate::provider::LiveSessions;

fn sql(error: rusqlite::Error) -> Refusal {
    Refusal(error.to_string())
}

const SELECTION_DETACH_REASON: &str = "Provider or model selection changed.";

/// `followsCurrentConversation` for a stored message.
pub(super) fn follows_current_conversation(message: &Value) -> bool {
    let present = |key: &str| message.get(key).is_some_and(|v| !v.is_null());
    present("delegatedCompletion")
        || message.get("followsThreadSelection") == Some(&json!(true))
        || (message.pointer("/notification/source/kind") == Some(&json!("monitor"))
            && !is_buffered_notification(message))
}

/// `isBufferedProviderNotification`.
pub(super) fn is_buffered_notification(message: &Value) -> bool {
    let present = |key: &str| message.get(key).is_some_and(|v| !v.is_null());
    str_field(message, "createdBy") == Some("agent")
        && str_field(message, "creationSource") == Some("provider")
        && present("notification")
        && !present("delegatedCompletion")
}

/// `providerThreadPredatesBoundary`: threads with no started run never cross it.
fn predates_boundary(provider_thread: &Value, boundary: i64) -> bool {
    boundary > 0
        && provider_thread["firstRunOrdinal"]
            .as_i64()
            .is_none_or(|first| first < boundary)
}

/// `rootProviderThreadsForProvider(...)[0]`.
fn latest_root_thread<'a>(
    candidates: &'a [Value],
    thread_id: &str,
    instance: &str,
    boundary: i64,
) -> Option<&'a Value> {
    let mut matching: Vec<&Value> = candidates
        .iter()
        .filter(|candidate| {
            str_field(candidate, "providerInstanceId") == Some(instance)
                && str_field(candidate, "appThreadId") == Some(thread_id)
                && candidate["ownerNodeId"].is_null()
                && !predates_boundary(candidate, boundary)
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
    matching.first().copied()
}

/// `conversationProviderThread`: the active provider thread, unless it predates the latest
/// fresh start; then the latest root thread past it.
fn conversation_thread<'a>(
    candidates: &'a [Value],
    thread: &Value,
    boundary: i64,
) -> Option<&'a Value> {
    let thread_id = str_field(thread, "id").unwrap_or_default();
    let active = candidates
        .iter()
        .find(|candidate| candidate["id"] == thread["activeProviderThreadId"])?;
    if !predates_boundary(active, boundary) {
        return Some(active);
    }
    candidates
        .iter()
        .filter(|candidate| {
            str_field(candidate, "appThreadId") == Some(thread_id)
                && candidate["ownerNodeId"].is_null()
                && !candidate["lastRunOrdinal"].is_null()
                && !predates_boundary(candidate, boundary)
        })
        .max_by_key(|candidate| candidate["lastRunOrdinal"].as_i64().unwrap_or(0))
        .or(Some(active))
}

/// `dispatchProviderThread`: wakes and fresh starts act on the active session; a message
/// continues the conversation; a delegated completion returns to its dispatching run's thread.
fn dispatch_thread<'a>(
    candidates: &'a [Value],
    thread: &Value,
    runs: &[Value],
    message: &Value,
    fresh: bool,
    boundary: i64,
) -> Option<&'a Value> {
    if fresh || message.get("notification").is_some_and(|n| !n.is_null()) {
        return candidates
            .iter()
            .find(|candidate| candidate["id"] == thread["activeProviderThreadId"]);
    }
    let parent = message
        .pointer("/delegatedCompletion/parentRunId")
        .and_then(Value::as_str)
        .and_then(|parent| runs.iter().find(|run| str_field(run, "id") == Some(parent)))
        .and_then(|run| {
            candidates
                .iter()
                .find(|candidate| candidate["id"] == run["providerThreadId"])
        });
    match parent {
        Some(parent) if !predates_boundary(parent, boundary) => Some(parent),
        _ => conversation_thread(candidates, thread, boundary),
    }
}

/// The live sessions bound to the thread (`projection.providerSessions`).
pub(super) fn thread_sessions(
    connection: &Connection,
    thread_id: &str,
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
    let mut out: Vec<Value> = Vec::new();
    for row in rows {
        let session = super::parse_payload(&row.map_err(sql)?).map_err(sql)?;
        if !out.iter().any(|known| known["id"] == session["id"]) {
            out.push(session);
        }
    }
    Ok(out)
}

pub(super) fn is_live(session: &Value) -> bool {
    !matches!(str_field(session, "status"), Some("stopped" | "error"))
}

/// `ProviderSessionTransition` as `ProviderSwitchService.plan` decides it.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum Transition {
    Reuse,
    SwitchModelInSession,
    RestartAndResume,
    CreateWithHandoff,
}

pub(super) struct SwitchPlan {
    instance_changed: bool,
    pub release: Vec<String>,
    pub transition: Transition,
}

/// `ProviderSwitchService.plan` for a thread on `current` moving to `target`.
pub(super) fn plan_switch(
    settings: &Map<String, Value>,
    thread: &Value,
    current: &Value,
    target: &Value,
    sessions: &[Value],
    candidates: &[Value],
) -> Result<SwitchPlan, Refusal> {
    let current_instance = str_field(current, "instanceId").unwrap_or_default();
    let target_instance = str_field(target, "instanceId").unwrap_or_default();
    let instance_changed = current_instance != target_instance;
    let mut current_sessions: Vec<&Value> = sessions
        .iter()
        .filter(|session| str_field(session, "providerInstanceId") == Some(current_instance))
        .collect();
    current_sessions.sort_by_key(|session| {
        std::cmp::Reverse(super::date_ms(session, "updatedAt").unwrap_or(0))
    });
    let current_session = current_sessions.iter().copied().find(|s| is_live(s));
    let negotiated = current_session
        .or(current_sessions.first().copied())
        .map(|session| &session["capabilities"]);
    let current_thread = candidates.iter().find(|candidate| {
        candidate["id"] == thread["activeProviderThreadId"]
            && str_field(candidate, "providerInstanceId") == Some(current_instance)
            && !candidate["nativeThreadRef"].is_null()
    });
    let has_current = current_session.is_some() || current_thread.is_some();
    let selection_changed = !same_selection(current, target);
    // `planSelectionTransition`: turn-scoped for every driver but the ACP family, which switches
    // models in place only when its session says it can.
    let selection_transition = (!instance_changed && selection_changed && has_current).then(|| {
        let Some(capabilities) = negotiated else {
            return Ok(Transition::SwitchModelInSession);
        };
        let driver = instance_driver(settings, current_instance);
        let acp = !matches!(
            driver.as_str(),
            "codex" | "claudeAgent" | "pi" | "muse" | "cursor" | "opencode"
        );
        if acp
            && current["model"] != target["model"]
            && capabilities["sessions"]["supportsModelSwitchInSession"] != json!(true)
        {
            return Err(Refusal(
                "The active ACP session does not expose a model-switch capability.".to_owned(),
            ));
        }
        Ok(Transition::SwitchModelInSession)
    });
    let transition = if !has_current {
        Transition::CreateWithHandoff
    } else {
        let current_driver = instance_driver(settings, current_instance);
        let target_driver = instance_driver(settings, target_instance);
        let continuation = |instance: &str, driver: &str| {
            crate::provider::status::continuation_group_key(
                driver,
                instance,
                settings
                    .get("providerInstances")
                    .and_then(|instances| instances.get(instance))
                    .unwrap_or(&Value::Null),
            )
        };
        if current_driver != target_driver
            || continuation(current_instance, &current_driver)
                != continuation(target_instance, &target_driver)
        {
            Transition::CreateWithHandoff
        } else if instance_changed {
            Transition::RestartAndResume
        } else if let Some(planned) = selection_transition {
            planned?
        } else {
            Transition::Reuse
        }
    };
    let release = sessions
        .iter()
        .filter(|session| is_live(session))
        .filter(|session| match transition {
            Transition::RestartAndResume => {
                current_session.is_some_and(|current| current["id"] == session["id"])
            }
            Transition::CreateWithHandoff => {
                str_field(session, "providerInstanceId") != Some(target_instance)
            }
            _ => false,
        })
        .filter_map(|session| str_field(session, "id").map(str::to_owned))
        .collect();
    Ok(SwitchPlan {
        instance_changed,
        release,
        transition,
    })
}

/// `isShownUserMessageItem`.
fn shown_user_message(item: &Value) -> bool {
    str_field(item, "type") == Some("user_message")
        && !(str_field(item, "inputIntent") == Some("queued_turn")
            && str_field(item, "status") == Some("pending"))
        && !str_field(item, "messageId").is_some_and(|id| id.starts_with("async-answer:"))
        && !(str_field(item, "text").is_some_and(|text| text.trim().to_lowercase() == "/compact")
            && item["attachments"].as_array().is_none_or(Vec::is_empty))
}

/// `modelSwitchSince`: the change a new run brings from the latest run the timeline shows.
pub(super) fn model_switch_since(
    connection: &Connection,
    thread_id: &str,
    runs: &[Value],
    to: &Value,
) -> Result<Option<Value>, Refusal> {
    let mut statement = connection
        .prepare(
            "SELECT payload_json FROM orchestration_v2_projection_turn_items
             WHERE thread_id = ?1 AND type = 'user_message'",
        )
        .map_err(sql)?;
    let shown: Vec<String> = statement
        .query_map([thread_id], |row| row.get::<_, String>(0))
        .map_err(sql)?
        .filter_map(|row| row.ok().and_then(|text| super::parse_payload(&text).ok()))
        .filter(shown_user_message)
        .filter_map(|item| str_field(&item, "messageId").map(str::to_owned))
        .collect();
    let mut previous: Option<&Value> = None;
    for run in runs {
        let anchors = !matches!(str_field(run, "status"), Some("rolled_back" | "queued"))
            && (str_field(run, "userMessageId").is_some_and(|id| shown.iter().any(|s| s == id))
                || !run["contextHandoffId"].is_null());
        if !anchors {
            continue;
        }
        if previous.is_none_or(|previous| super::delivery::ran_after(run, previous)) {
            previous = Some(run);
        }
    }
    Ok(previous
        .map(|run| &run["modelSelection"])
        .filter(|from| !same_selection(from, to))
        .map(|from| json!({"from": from, "to": to})))
}

pub struct QueueStep {
    pub events: Vec<Event>,
    pub effects: Vec<Effect>,
    /// The queue is held, but a buffered wake in it can start.
    pub wakes_go: bool,
}

/// `startNextQueuedRun` once the thread is idle: the next unheld queued run starts. A system
/// write, so it records no receipt.
#[allow(clippy::too_many_lines)]
pub fn decide_start_next_queued(
    connection: &Connection,
    thread_id: &str,
    selected: Option<&str>,
    trigger: Trigger,
    settings: &Map<String, Value>,
    live: &LiveSessions,
) -> Result<Option<QueueStep>, Refusal> {
    let Ok(thread) = super::mutations::load_thread(connection, thread_id) else {
        return Ok(None);
    };
    if thread.get("archivedAt").is_some_and(|a| !a.is_null())
        || thread.get("deletedAt").is_some_and(|d| !d.is_null())
        || super::thread_move::holds_queue(&thread)
        || active_or_capturing_run(connection, thread_id)?.is_some()
    {
        return Ok(None);
    }
    // `nextQueuedRun`: the first unheld run in delivery order, unless one was picked.
    let Some(stored_run) =
        queued_runs(connection, thread_id)?
            .into_iter()
            .find(|run| match selected {
                Some(selected) => str_field(run, "id") == Some(selected),
                None => run.get("queueHeld") != Some(&json!(true)),
            })
    else {
        return Ok(None);
    };
    let run_id = str_field(&stored_run, "id").unwrap_or_default().to_owned();
    let node_id = str_field(&stored_run, "rootNodeId")
        .unwrap_or_default()
        .to_owned();
    let message = require(
        connection,
        "orchestration_v2_projection_messages",
        "message_id",
        str_field(&stored_run, "userMessageId").unwrap_or_default(),
        "Message",
    )?;
    // `queuedRunModelSelection`: a message that follows the conversation runs on the thread's pick.
    let follows_current = follows_current_conversation(&message);
    let model_selection = if follows_current {
        thread["modelSelection"].clone()
    } else {
        stored_run["modelSelection"].clone()
    };
    let instance_id = str_field(&model_selection, "instanceId")
        .unwrap_or_default()
        .to_owned();
    let records = Records::load(connection, thread_id).map_err(sql)?;
    let runs = &records.runs;
    match queue_hold::decide(connection, &thread, runs, &instance_id, trigger, settings)? {
        Some(Hold::Wait) => return Ok(None),
        Some(Hold::Runs { wakes_go, held }) => {
            return Ok(Some(QueueStep {
                events: held,
                effects: Vec::new(),
                wakes_go,
            }));
        }
        None => {}
    }
    super::goal_command::ensure_supported(
        settings,
        &instance_id,
        str_field(&message, "text").unwrap_or_default(),
        message["attachments"].as_array().map_or(0, Vec::len),
    )?;
    // Queued ordinals move after runs that started while they waited.
    let queued_ordinal = stored_run["ordinal"].as_i64().unwrap_or_default();
    let newer: Vec<String> = runs
        .iter()
        .filter(|run| {
            str_field(run, "status") != Some("queued")
                && run["ordinal"].as_i64().unwrap_or_default() > queued_ordinal
        })
        .filter_map(|run| str_field(run, "id").map(str::to_owned))
        .collect();
    let started_ahead = !newer.is_empty()
        && connection
            .query_row(
                "SELECT EXISTS (SELECT 1 FROM orchestration_v2_projection_turn_items
                 WHERE thread_id = ?1 AND type IN ('user_message', 'notification')
                   AND run_id IN (SELECT value FROM json_each(?2)))",
                rusqlite::params![thread_id, json!(newer).to_string()],
                |row| row.get::<_, bool>(0),
            )
            .map_err(sql)?;
    let ordinal = if started_ahead {
        next_run_ordinal(connection, thread_id)?
    } else {
        queued_ordinal
    };
    let command_id = format!("command:system:start-queued:{run_id}");
    let stored_thread_id = str_field(&stored_run, "providerThreadId")
        .unwrap_or_default()
        .to_owned();
    let candidates = provider_threads(connection, thread_id)?;
    let stored_thread = candidates
        .iter()
        .find(|candidate| str_field(candidate, "id") == Some(stored_thread_id.as_str()))
        .cloned()
        .ok_or_else(|| Refusal(format!("Queued run {run_id} is missing projection state.")))?;
    let root_node = read_payload(
        connection,
        "orchestration_v2_projection_nodes",
        "node_id",
        &node_id,
    )
    .map_err(sql)?;
    let attempt = str_field(&stored_run, "activeAttemptId")
        .map(|attempt_id| {
            read_payload(
                connection,
                "orchestration_v2_projection_run_attempts",
                "attempt_id",
                attempt_id,
            )
        })
        .transpose()
        .map_err(sql)?
        .flatten();
    let now = crate::time::now_iso();
    let driver = instance_driver(settings, &instance_id);
    let fresh = stored_run.get("freshContext") == Some(&json!(true));
    let boundary_now = records.context_boundary();
    let active_thread = dispatch_thread(&candidates, &thread, runs, &message, fresh, boundary_now);
    let boundary = if fresh { ordinal } else { boundary_now };
    let follows_latest = !fresh
        && (follows_current
            || str_field(&stored_thread, "providerInstanceId") != Some(instance_id.as_str())
            || predates_boundary(&stored_thread, boundary));
    let target_thread: Option<Value> = if follows_latest {
        match active_thread {
            Some(active)
                if str_field(active, "providerInstanceId") == Some(instance_id.as_str())
                    && !predates_boundary(active, boundary) =>
            {
                Some(active.clone())
            }
            _ => latest_root_thread(&candidates, thread_id, &instance_id, boundary).cloned(),
        }
    } else if fresh
        && (str_field(&stored_thread, "providerInstanceId") != Some(instance_id.as_str())
            || !stored_thread["firstRunOrdinal"].is_null()
            || !stored_thread["nativeThreadRef"].is_null())
    {
        None
    } else {
        Some(stored_thread.clone())
    };
    let queued_thread = target_thread.unwrap_or_else(|| {
        // The queue reserved `pending:<run>` for this run; another instance takes its own row.
        let native = if fresh {
            format!("pending:{run_id}:fresh")
        } else if str_field(&stored_thread, "providerInstanceId") == Some(instance_id.as_str()) {
            format!("pending:{run_id}")
        } else {
            format!("pending:{run_id}:{instance_id}")
        };
        json!({
            "id": format!("provider-thread:provider:{driver}:native-thread:{}", ids::enc(&native)),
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
    let queued_thread_id = str_field(&queued_thread, "id")
        .unwrap_or_default()
        .to_owned();
    let selection_changed = !same_selection(&thread["modelSelection"], &model_selection);
    // The picker may already have moved ahead of the native conversation.
    let switch_from_active = follows_current
        && active_thread
            .is_some_and(|active| str_field(active, "providerInstanceId") != Some(&instance_id));
    let sessions = thread_sessions(connection, thread_id)?;
    let switch_plan = if selection_changed || switch_from_active {
        let mut current = thread["modelSelection"].clone();
        let mut planned_thread = thread.clone();
        if switch_from_active && let Some(active) = active_thread {
            current["instanceId"] = active["providerInstanceId"].clone();
            planned_thread["modelSelection"] = current.clone();
        }
        Some(plan_switch(
            settings,
            &planned_thread,
            &current,
            &model_selection,
            &sessions,
            &candidates,
        )?)
    } else {
        None
    };
    let released = |id: &str| {
        switch_plan
            .as_ref()
            .is_some_and(|plan| plan.release.iter().any(|known| known == id))
    };
    let mut releasable: Vec<&Value> = sessions
        .iter()
        .filter(|session| {
            is_live(session) && released(str_field(session, "id").unwrap_or_default())
        })
        .collect();
    if fresh {
        // `sessionsReleasedByFreshContext`.
        let active_session =
            active_thread.and_then(|active| str_field(active, "providerSessionId"));
        for session in &sessions {
            if active_session.is_some_and(|id| str_field(session, "id") == Some(id))
                && is_live(session)
                && session["capabilities"]["sessions"]["supportsMultipleProviderThreadsPerSession"]
                    != json!(true)
                && !releasable.iter().any(|known| known["id"] == session["id"])
            {
                releasable.push(session);
            }
        }
    }
    let ends_busy = fresh && message.get("scheduledTaskId").is_none_or(Value::is_null);
    let busy: Vec<String> = if ends_busy {
        Vec::new()
    } else {
        releasable
            .iter()
            .filter(|session| {
                session["id"]
                    .as_str()
                    .is_some_and(|id| live.busy.iter().any(|busy| busy == id))
            })
            .filter_map(|session| str_field(session, "id").map(str::to_owned))
            .collect()
    };
    let restart = switch_plan
        .as_ref()
        .is_some_and(|plan| plan.transition == Transition::RestartAndResume);
    if !busy.is_empty() && !fresh && restart {
        // A restart resumes the busy session's native thread, so the queue waits for its work.
        let events = queued_runs(connection, thread_id)?
            .into_iter()
            .map(|mut run| {
                let id = str_field(&run, "id").map(str::to_owned);
                let instance = str_field(&run, "providerInstanceId").map(str::to_owned);
                run["queueHeld"] = json!(true);
                Event::new(thread_id, "run.updated", &now, canonical_run(run))
                    .run(id.as_deref())
                    .instance(instance.as_deref())
            })
            .collect();
        return Ok(Some(QueueStep {
            events,
            effects: Vec::new(),
            wakes_go: false,
        }));
    }
    let to_detach: Vec<&Value> = releasable
        .into_iter()
        .filter(|session| !busy.iter().any(|id| session["id"] == json!(id)))
        .collect();
    let can_resume_across = !fresh
        && restart
        && switch_plan
            .as_ref()
            .is_some_and(|plan| plan.instance_changed)
        && active_thread.is_some_and(|active| !active["nativeThreadRef"].is_null());
    let delivery_thread = match active_thread {
        Some(active) if can_resume_across => {
            let mut delivery = queued_thread.clone();
            for key in [
                "status",
                "nativeThreadRef",
                "nativeConversationHeadRef",
                "nativeMetadata",
            ] {
                delivery[key] = super::or_null(active, key);
            }
            delivery
        }
        _ => queued_thread.clone(),
    };
    let latest_source = runs.iter().rev().find(|run| is_handoff_source(run));
    let target_last = last_delivered_run(&records, &queued_thread_id);
    let covered: Vec<&Value> = match latest_source {
        Some(latest)
            if !fresh
                && !can_resume_across
                && str_field(latest, "providerInstanceId") != Some(instance_id.as_str()) =>
        {
            let latest_ordinal = latest["ordinal"].as_i64().unwrap_or(0);
            let target_last_ordinal = target_last
                .and_then(|run| run["ordinal"].as_i64())
                .unwrap_or(0);
            runs.iter()
                .filter(|run| {
                    let ordinal = run["ordinal"].as_i64().unwrap_or(0);
                    is_handoff_source(run)
                        && ordinal >= boundary
                        && ordinal > target_last_ordinal
                        && ordinal <= latest_ordinal
                })
                .collect()
        }
        _ => Vec::new(),
    };
    let needs_full = delivery_thread["nativeThreadRef"].is_null();
    let imported = handoff_turn::legacy_import_items(connection, &thread, boundary).map_err(sql)?;
    let has_completed = runs
        .iter()
        .any(|run| str_field(run, "status") == Some("completed"));
    let handoff = match (covered.first(), covered.last(), latest_source) {
        (Some(first), Some(last), Some(latest)) => {
            let run_ids: Vec<String> = covered
                .iter()
                .filter_map(|run| str_field(run, "id").map(str::to_owned))
                .collect();
            let mut items = if needs_full && boundary == 0 {
                super::fork_dispatch::inherited_history_items(connection, &thread)?
            } else {
                Vec::new()
            };
            if needs_full && has_completed {
                items.extend(imported.iter().cloned());
            }
            items.extend(
                handoff_turn::switch_history(connection, thread_id, Some(&run_ids)).map_err(sql)?,
            );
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
                    id: handoff_turn::handoff_id(thread_id, from_instance, &instance_id),
                    thread_id,
                    source_thread_id: None,
                    target_run_id: &run_id,
                    transfer_id: json!(transfer),
                    from_provider_thread_ids: from_threads,
                    to_provider_thread_id: &queued_thread_id,
                    covered: (
                        first["ordinal"].as_i64().unwrap_or(0),
                        last["ordinal"].as_i64().unwrap_or(0),
                    ),
                    strategy: if needs_full {
                        "full_thread_summary"
                    } else {
                        "delta_since_target_last_seen"
                    },
                    created_at: &now,
                },
                &items,
                runs,
            );
            Some((prepared, transfer, latest))
        }
        _ => None,
    };
    let legacy = (needs_full && !has_completed && !imported.is_empty()).then(|| {
        handoff::prepare_legacy_import(
            thread_id,
            &run_id,
            &queued_thread_id,
            &instance_id,
            &imported,
            &now,
        )
    });
    let active_handoff = handoff
        .as_ref()
        .map(|(prepared, _, _)| prepared)
        .or(legacy.as_ref());
    // The thread may have moved between worktree and checkout while this message waited.
    let stored_scope = root_node
        .as_ref()
        .and_then(|node| str_field(node, "checkpointScopeId"))
        .map(|scope_id| {
            read_payload(
                connection,
                "orchestration_v2_projection_checkpoint_scopes",
                "scope_id",
                scope_id,
            )
        })
        .transpose()
        .map_err(sql)?
        .flatten();
    let execution_cwd = match (
        stored_scope.as_ref().and_then(|s| str_field(s, "cwd")),
        str_field(&thread, "worktreePath"),
    ) {
        (Some(cwd), Some(worktree)) if cwd == worktree => cwd.to_owned(),
        (_, Some(worktree)) => worktree.to_owned(),
        _ => project_root(
            connection,
            str_field(&thread, "projectId").unwrap_or_default(),
        )?,
    };
    let reusable_scope = stored_scope
        .as_ref()
        .filter(|scope| str_field(scope, "cwd") == Some(execution_cwd.as_str()));
    let scope = reusable_scope.cloned().unwrap_or_else(|| {
        json!({
            "id": ids::root_scope(thread_id),
            "threadId": thread_id,
            "runId": run_id,
            "nodeId": node_id,
            "parentScopeId": null,
            "providerThreadId": queued_thread_id,
            "kind": "root_run",
            "ordinalWithinParent": 0,
            "advancesAppRunCount": true,
            "cwd": execution_cwd,
            "createdAt": now,
        })
    });
    let session_id = match str_field(&queued_thread, "providerSessionId") {
        Some(id) if !can_resume_across && !released(id) => id.to_owned(),
        _ => crate::provider::session_id_for(&driver, &instance_id, thread_id),
    };
    let mut provider_thread = delivery_thread.clone();
    provider_thread["providerSessionId"] = json!(session_id);
    provider_thread["status"] = json!(if str_field(&delivery_thread, "status") == Some("error") {
        "error"
    } else {
        "not_loaded"
    });
    if queued_thread["firstRunOrdinal"].is_null() {
        provider_thread["firstRunOrdinal"] = json!(ordinal);
    } else {
        provider_thread["firstRunOrdinal"] = queued_thread["firstRunOrdinal"].clone();
    }
    provider_thread["lastRunOrdinal"] = json!(ordinal);
    let mut handoff_ids = queued_thread["handoffIds"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    for prepared in handoff
        .iter()
        .map(|(prepared, _, _)| prepared)
        .chain(&legacy)
    {
        if !handoff_ids.contains(&prepared["id"]) {
            handoff_ids.push(prepared["id"].clone());
        }
    }
    provider_thread["handoffIds"] = json!(handoff_ids);
    provider_thread["updatedAt"] = json!(now);
    for (key, default) in [("pendingBackgroundTasks", json!([])), ("goal", Value::Null)] {
        if provider_thread.get(key).is_none() {
            provider_thread[key] = default;
        }
    }
    let mut run = stored_run.clone();
    run["modelSelection"] = model_selection.clone();
    run["providerInstanceId"] = json!(instance_id);
    run["providerThreadId"] = json!(queued_thread_id);
    run["ordinal"] = json!(ordinal);
    run["status"] = json!("starting");
    run["queuePosition"] = Value::Null;
    run["startedAt"] = Value::Null;
    run["contextHandoffId"] = active_handoff.map_or(Value::Null, |prepared| prepared["id"].clone());
    // Resuming can clear the hold before the stopped run ends; its Stop still makes this explicit.
    let stopped = match super::commands::latest_executed_run(runs) {
        Some(ended) => super::commands::run_stopped(
            connection,
            thread_id,
            str_field(ended, "id").unwrap_or_default(),
        )?,
        None => false,
    };
    let delivery = if stored_run["queueHeld"] == true || trigger != Trigger::RunEnded || stopped {
        "explicit-queue"
    } else {
        "automatic-queue"
    };
    if let Some(started) = super::delivery::wake_work_started_at(
        connection,
        thread_id,
        &message,
        stored_run.get("restartContinuationOfRunId").is_some(),
        delivery,
    )? {
        run["workStartedAt"] = started;
    }
    let run = canonical_run(run);
    let mut item = json!({
        "id": ids::user_turn_item(str_field(&message, "id").unwrap_or_default()),
        "threadId": thread_id,
        "runId": run_id,
        "nodeId": node_id,
        "providerThreadId": queued_thread_id,
        "providerTurnId": null,
        "nativeItemRef": null,
        "parentItemId": null,
        "ordinal": ordinal * 100,
        "status": "completed",
        "title": null,
        "type": "user_message",
        "messageId": message["id"],
        "text": message["text"],
        "attachments": message.get("attachments").cloned().unwrap_or_else(|| json!([])),
    });
    if let Some(context) = message.get("context") {
        item["context"] = context.clone();
    }
    item["createdBy"] = super::or_null(&message, "createdBy");
    item["creationSource"] = super::or_null(&message, "creationSource");
    for key in [
        "scheduledTaskId",
        "senderThreadId",
        "linkedSender",
        "idleCompaction",
    ] {
        if let Some(value) = message.get(key).filter(|v| !v.is_null()) {
            item[key] = value.clone();
        }
    }
    if fresh {
        item["freshContext"] = json!(true);
    }
    item["inputIntent"] = json!("queued_turn");
    item["startedAt"] = json!(now);
    item["completedAt"] = json!(now);
    item["updatedAt"] = json!(now);
    if active_handoff.is_none()
        && let Some(switch) = model_switch_since(connection, thread_id, runs, &model_selection)?
    {
        item["modelSwitch"] = switch;
    }
    let item = super::notification::turn_item(
        canonical_user_item(item),
        &message,
        &super::delegation::subagents(connection, thread_id)?,
    );
    let tag = |event: Event| {
        event
            .run(Some(&run_id))
            .node(Some(&node_id))
            .instance(Some(&instance_id))
    };
    let mut events = Vec::new();
    if selection_changed {
        let kind = if str_field(&thread, "providerInstanceId") == Some(instance_id.as_str()) {
            "thread.model-selection-updated"
        } else {
            "thread.provider-switched"
        };
        let mut payload = thread.clone();
        payload["providerInstanceId"] = json!(instance_id);
        payload["modelSelection"] = model_selection.clone();
        payload["updatedAt"] = json!(now);
        events.push(
            Event::new(
                thread_id,
                kind,
                &now,
                super::mutations::canonical_thread(payload),
            )
            .instance(Some(&instance_id)),
        );
    }
    if let Some((prepared, transfer, latest)) = &handoff {
        events.push(
            Event::new(
                thread_id,
                "context-transfer.created",
                &now,
                json!({
                    "id": transfer,
                    "type": "provider_handoff",
                    "sourceThreadId": thread_id,
                    "targetThreadId": thread_id,
                    "sourcePoint": handoff_source_point(&records, &candidates, thread_id, latest),
                    "basePoint": match target_last {
                        Some(base) if !needs_full => handoff_source_point(&records, &candidates, thread_id, base),
                        _ => Value::Null,
                    },
                    "sourceProviderInstanceId": latest["providerInstanceId"],
                    "targetProviderInstanceId": instance_id,
                    "targetRunId": run_id,
                    "status": "consumed",
                    "resolution": {
                        "strategy": if needs_full { "portable_context" } else { "delta_context" },
                        "contextHandoffId": prepared["id"],
                    },
                    "createdBy": message["createdBy"],
                    "error": null,
                    "createdAt": now,
                    "updatedAt": now,
                    "consumedAt": now,
                }),
            )
            .run(Some(&run_id))
            .instance(Some(&instance_id)),
        );
        events.push(
            Event::new(thread_id, "context-handoff.updated", &now, prepared.clone())
                .run(Some(&run_id))
                .instance(Some(&instance_id)),
        );
    }
    if let Some(legacy) = &legacy {
        events.push(
            Event::new(thread_id, "context-handoff.updated", &now, legacy.clone())
                .run(Some(&run_id))
                .instance(Some(&instance_id)),
        );
    }
    if let Some(prepared) = active_handoff {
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
        events.push(tag(Event::new(
            thread_id,
            "turn-item.updated",
            &now,
            json!({
                "id": ids::run_signal_item(&run_id, &signal),
                "threadId": thread_id,
                "runId": run_id,
                "nodeId": node_id,
                "providerThreadId": queued_thread_id,
                "providerTurnId": null,
                "nativeItemRef": null,
                "parentItemId": null,
                "ordinal": ordinal * 100 - 1,
                "status": "completed",
                "title": if handoff.is_some() { "Provider handoff" } else { "Imported context" },
                "startedAt": now,
                "completedAt": now,
                "updatedAt": now,
                "type": "handoff",
                "contextHandoffId": prepared["id"],
                "fromProviderThreadIds": prepared["fromProviderThreadIds"],
                "toProviderThreadId": prepared["toProviderThreadId"],
                "fromProviderInstanceIds": from_instances,
                "toProviderInstanceId": instance_id,
                "fromModelSelections": from_selections.into_iter().map(|(_, s)| s).collect::<Vec<_>>(),
                "toModel": model_selection["model"],
                "strategy": prepared["strategy"],
                "summary": prepared["summaryText"],
            }),
        )));
    }
    let detach_reason = if fresh {
        FRESH_CONTEXT_DETACH_REASON
    } else {
        SELECTION_DETACH_REASON
    };
    let mut effects = Vec::new();
    for session in &to_detach {
        let id = str_field(session, "id").unwrap_or_default();
        events.push(
            Event::new(
                thread_id,
                "provider-session.detached",
                &now,
                json!({"providerSessionId": id, "detachedAt": now, "reason": detach_reason}),
            )
            .driver(str_field(session, "driver"))
            .instance(str_field(session, "providerInstanceId")),
        );
        let mut request = json!({"type": "provider-session.detach", "providerSessionId": id, "detail": detach_reason});
        if can_resume_across
            && let Some(active) = active_thread
            && str_field(active, "providerSessionId") == Some(id)
        {
            request["handoffProviderThread"] = canonical_provider_thread(active.clone());
            request["handoffRunId"] = json!(run_id);
        }
        effects.push(Effect {
            id: format!("effect:{command_id}:provider-session.detach:{id}"),
            command_id: command_id.clone(),
            thread_id: thread_id.to_owned(),
            request,
        });
    }
    let identity_changed = reusable_scope.is_none()
        || stored_thread_id != queued_thread_id
        || attempt
            .as_ref()
            .is_some_and(|a| str_field(a, "providerInstanceId") != Some(instance_id.as_str()));
    if identity_changed {
        let mut scope_payload = scope.clone();
        scope_payload["providerThreadId"] = json!(queued_thread_id);
        events.push(tag(Event::new(
            thread_id,
            "checkpoint-scope.created",
            &now,
            scope_payload,
        )));
        if let Some(mut node) = root_node.clone() {
            node["providerThreadId"] = json!(queued_thread_id);
            node["checkpointScopeId"] = scope["id"].clone();
            events.push(tag(Event::new(thread_id, "node.updated", &now, node)));
        }
        if let Some(mut attempt) = attempt.clone() {
            attempt["providerInstanceId"] = json!(instance_id);
            attempt["providerThreadId"] = json!(queued_thread_id);
            events.push(tag(Event::new(
                thread_id,
                "run-attempt.updated",
                &now,
                attempt,
            )));
        }
    }
    events.extend([
        Event::new(
            thread_id,
            "provider-thread.updated",
            &now,
            canonical_provider_thread(provider_thread),
        )
        .instance(Some(&instance_id)),
        tag(Event::new(thread_id, "turn-item.updated", &now, item)),
        tag(Event::new(thread_id, "run.updated", &now, run)),
    ]);
    effects.push(Effect {
        id: format!(
            "effect:{command_id}:provider-turn.start:{run_id}:{}",
            ids::event()
        ),
        command_id,
        thread_id: thread_id.to_owned(),
        request: json!({"type": "provider-turn.start", "runId": run_id}),
    });
    Ok(Some(QueueStep {
        events,
        effects,
        wakes_go: false,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn two_accounts_on_one_home_resume_the_native_thread() {
        let instance =
            |home: &str| json!({"driver": "codex", "enabled": true, "config": {"homePath": home}});
        let settings = json!({"providerInstances": {
            "one": instance("/home/a"), "two": instance("/home/a"), "other": instance("/home/b")}});
        let thread = json!({"id": "t", "activeProviderThreadId": "pt"});
        let session = |id: &str, instance: &str| json!({"id": id, "providerInstanceId": instance, "status": "ready"});
        let sessions = [session("s1", "one"), session("s3", "third")];
        let threads = [json!({"id": "pt", "providerInstanceId": "one", "nativeThreadRef": {}})];
        let plan = |target: &str| {
            let plan = plan_switch(
                settings.as_object().unwrap(),
                &thread,
                &json!({"instanceId": "one", "model": "m"}),
                &json!({"instanceId": target, "model": "m"}),
                &sessions,
                &threads,
            );
            plan.ok().map(|plan| (plan.transition, plan.release))
        };
        assert_eq!(
            plan("two"),
            Some((Transition::RestartAndResume, vec!["s1".into()]))
        );
        assert_eq!(
            plan("other"),
            Some((
                Transition::CreateWithHandoff,
                vec!["s1".into(), "s3".into()]
            ))
        );
    }
}
