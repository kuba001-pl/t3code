//! `disposeDelegatedCompletionCohort`: the results a run's delegated tasks still owe it are
//! dropped, so nothing wakes a thread that was stopped, settled, archived or deleted. Every
//! record is read as the events already planned leave it.

use rusqlite::Connection;
use serde_json::{Value, json};

use super::delegation::subagents;
use super::delivery::{delivery_state, message_by_id, run_by_id, task_event, task_ids_of};
use super::engine::Refusal;
use super::mutations::{queued_cancel_events, runs};
use super::sink::Event;
use super::str_field;

fn planned<'a>(events: &'a [Event], kind: &str, id: &str) -> Option<&'a Value> {
    events
        .iter()
        .rev()
        .find(|event| event.kind == kind && str_field(&event.payload, "id") == Some(id))
        .map(|event| &event.payload)
}

fn current_run(
    connection: &Connection,
    events: &[Event],
    run_id: &str,
) -> Result<Option<Value>, Refusal> {
    match planned(events, "run.updated", run_id) {
        Some(run) => Ok(Some(run.clone())),
        None => run_by_id(connection, run_id),
    }
}

fn app_owned(connection: &Connection, thread_id: &str) -> Result<Vec<Value>, Refusal> {
    let mut tasks = subagents(connection, thread_id)?;
    tasks.retain(|task| task["origin"] == "app_owned");
    Ok(tasks)
}

fn owed(task: &Value) -> bool {
    !matches!(
        delivery_state(task),
        Some("acknowledged" | "delivered" | "disposed")
    )
}

pub struct Disposal<'a> {
    pub disposition: &'static str,
    pub cancel_queued_wake: bool,
    /// An interrupted or cancelled wake drops only the results it carried; the cohort stays open
    /// while a sibling's result is still owed.
    pub wake_task_ids: Option<&'a [String]>,
}

impl<'a> Disposal<'a> {
    fn stopped(wake_task_ids: Option<&'a [String]>) -> Self {
        Self {
            disposition: "stopped",
            cancel_queued_wake: true,
            wake_task_ids,
        }
    }
}

pub fn dispose(
    connection: &Connection,
    thread_id: &str,
    parent_run_id: &str,
    disposal: &Disposal<'_>,
    now: &str,
    events: &mut Vec<Event>,
) -> Result<(), Refusal> {
    let Some(mut run) = current_run(connection, events, parent_run_id)? else {
        return Ok(());
    };
    let cohort = run["delegatedCompletion"].clone();
    let mut tasks = app_owned(connection, thread_id)?;
    tasks.retain(|task| task["runId"] == parent_run_id);
    if !cohort.is_object() && tasks.is_empty() {
        return Ok(());
    }
    for task in &mut tasks {
        let id = str_field(task, "id").unwrap_or_default();
        if let Some(update) = planned(events, "subagent.updated", id) {
            *task = update.clone();
        }
    }
    let kept = |task: &Value| {
        cohort["disposition"] == "open"
            && owed(task)
            && disposal
                .wake_task_ids
                .is_some_and(|wake| !wake.iter().any(|id| task["id"] == id.as_str()))
    };
    let stays_open = tasks.iter().any(kept);
    if !stays_open {
        run["delegatedCompletion"] = json!({
            "disposition": if cohort["disposition"] == "disposed" {
                "disposed"
            } else {
                disposal.disposition
            },
            "nextGeneration": cohort["nextGeneration"].as_i64().unwrap_or(1),
            "delivery": null,
        });
    }
    events.push(
        Event::new(thread_id, "run.updated", now, run.clone())
            .run(Some(parent_run_id))
            .node(str_field(&run, "rootNodeId"))
            .instance(str_field(&run, "providerInstanceId")),
    );
    for mut task in tasks.into_iter().filter(|task| owed(task) && !kept(task)) {
        task["completionDelivery"] = json!({"state": "disposed", "observedByRunId": null});
        task["updatedAt"] = json!(now);
        events.push(task_event(thread_id, &task, now));
    }
    if stays_open || !disposal.cancel_queued_wake {
        return Ok(());
    }
    let wake_run_id = match str_field(&cohort["delivery"], "messageId") {
        Some(message_id) => message_by_id(connection, message_id)?
            .and_then(|message| str_field(&message, "runId").map(str::to_owned)),
        None => None,
    };
    if let Some(wake_run_id) = wake_run_id
        && let Some(wake) = current_run(connection, events, &wake_run_id)?
        && wake["status"] == "queued"
    {
        events.extend(queued_cancel_events(connection, thread_id, &wake, now)?);
    }
    Ok(())
}

/// `disposeAllDelegatedCompletionCohorts`, for a thread that is archived or deleted: its queued
/// wakes are already cancelled.
pub fn dispose_all(
    connection: &Connection,
    thread_id: &str,
    now: &str,
    events: &mut Vec<Event>,
) -> Result<(), Refusal> {
    let mut run_ids: Vec<String> = Vec::new();
    let with_cohort = runs(connection, thread_id)?
        .into_iter()
        .filter(|run| run["delegatedCompletion"].is_object())
        .filter_map(|run| str_field(&run, "id").map(str::to_owned));
    let with_task = app_owned(connection, thread_id)?
        .into_iter()
        .filter_map(|task| str_field(&task, "runId").map(str::to_owned));
    for run_id in with_cohort.chain(with_task) {
        if !run_ids.contains(&run_id) {
            run_ids.push(run_id);
        }
    }
    let disposal = Disposal {
        disposition: "disposed",
        cancel_queued_wake: false,
        wake_task_ids: None,
    };
    for run_id in &run_ids {
        dispose(connection, thread_id, run_id, &disposal, now, events)?;
    }
    Ok(())
}

/// The runs whose delegated results Stop drops (`holdStoppedThread`): `first`, then every run
/// with a delivery and every run a task still owes a result.
pub fn dispose_stopped(
    connection: &Connection,
    thread_id: &str,
    first: Option<&str>,
    now: &str,
    events: &mut Vec<Event>,
) -> Result<(), Refusal> {
    let mut run_ids: Vec<String> = first.map(str::to_owned).into_iter().collect();
    let delivering = runs(connection, thread_id)?
        .into_iter()
        .filter(|run| run["delegatedCompletion"]["delivery"].is_object())
        .filter_map(|run| str_field(&run, "id").map(str::to_owned));
    let owing = app_owned(connection, thread_id)?
        .into_iter()
        .filter(owed)
        .filter_map(|task| str_field(&task, "runId").map(str::to_owned));
    for run_id in delivering.chain(owing) {
        if !run_ids.contains(&run_id) {
            run_ids.push(run_id);
        }
    }
    let disposal = Disposal::stopped(None);
    for run_id in &run_ids {
        dispose(connection, thread_id, run_id, &disposal, now, events)?;
    }
    Ok(())
}

/// The run whose tasks a wake reports, and the tasks it reports.
pub fn wake_owner(message: Option<&Value>) -> Option<(String, Vec<String>)> {
    let ownership = &message?["delegatedCompletion"];
    let parent = str_field(ownership, "parentRunId")?.to_owned();
    Some((parent, task_ids_of(ownership)))
}

/// What an interrupt that leaves the queue running drops: the results the interrupted run was
/// owed and, when it was a wake itself, the ones it carried.
pub fn dispose_interrupted(
    connection: &Connection,
    thread_id: &str,
    run: &Value,
    now: &str,
    events: &mut Vec<Event>,
) -> Result<(), Refusal> {
    let run_id = str_field(run, "id").unwrap_or_default();
    let message = message_by_id(
        connection,
        str_field(run, "userMessageId").unwrap_or_default(),
    )?;
    if let Some((parent, task_ids)) = wake_owner(message.as_ref()).filter(|(id, _)| id != run_id) {
        let carried = Disposal::stopped(Some(&task_ids));
        dispose(connection, thread_id, &parent, &carried, now, events)?;
    }
    dispose(
        connection,
        thread_id,
        run_id,
        &Disposal::stopped(None),
        now,
        events,
    )
}
