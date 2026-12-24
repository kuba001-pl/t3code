//! `RestartBackgroundNote`: what a run records about background work a restart or shutdown cut,
//! so the agent's continuation can restart what it was waiting on.

use std::collections::HashSet;

use rusqlite::Connection;
use serde_json::{Value, json};

use super::delivery::ran_after;
use super::sink::{Effect, Event};
use super::str_field;

pub(super) const MAX_LABEL_LENGTH: usize = 160;

/// `compactLabel`: whitespace collapsed, bounded in UTF-16 units like the TS string it mirrors.
pub(super) fn compact_label(value: &Value, max: usize) -> Option<String> {
    let text = value
        .as_str()?
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    if text.is_empty() {
        return None;
    }
    let units: Vec<u16> = text.encode_utf16().collect();
    if units.len() <= max {
        return Some(text);
    }
    // Half an emoji would serialize to a lone surrogate, which provider JSON parsers reject.
    let last = units[max - 2];
    let end = if (0xd800..=0xdbff).contains(&last) {
        max - 2
    } else {
        max - 1
    };
    Some(format!("{}…", String::from_utf16_lossy(&units[..end])))
}

fn utf16_len(text: &str) -> usize {
    text.encode_utf16().count()
}

/// `labelWithId`: a bounded label that keeps its id suffix whole whenever it fits.
pub(super) fn label_with_id(name: &Value, fallback: &str, suffix: &str) -> String {
    let budget = MAX_LABEL_LENGTH.saturating_sub(utf16_len(suffix));
    if budget < 2 {
        return compact_label(&json!(format!("{fallback}{suffix}")), MAX_LABEL_LENGTH)
            .unwrap_or_else(|| fallback.to_owned());
    }
    let head = compact_label(name, budget)
        .or_else(|| compact_label(&json!(fallback), budget))
        .unwrap_or_default();
    format!("{head}{suffix}")
}

/// `cancelledTurnItemWork`; `resume_id` overrides a native subagent's id for native resume.
pub fn cancelled_turn_item_work(item: &Value, resume_id: Option<&str>) -> Option<Value> {
    let id = item["id"].clone();
    match str_field(item, "type")? {
        "subagent" => {
            let native_id = (str_field(item, "origin") == Some("provider_native"))
                .then(|| resume_id.or_else(|| str_field(&item["nativeItemRef"], "nativeId")))
                .flatten();
            let suffix = match native_id {
                None => String::new(),
                Some(native) if item["nativeItemRef"]["driver"] == "claudeAgent" => {
                    format!(" (id {native}; resume it with SendMessage to '{native}')")
                }
                Some(native) => format!(" (id {native})"),
            };
            let name = if compact_label(&item["title"], MAX_LABEL_LENGTH).is_none() {
                &item["prompt"]
            } else {
                &item["title"]
            };
            Some(
                json!({"kind": "subagent", "label": label_with_id(name, "subagent", &suffix), "id": id}),
            )
        }
        "command_execution" => {
            let label = compact_label(&item["input"], MAX_LABEL_LENGTH)
                .or_else(|| compact_label(&item["title"], MAX_LABEL_LENGTH))
                .unwrap_or_else(|| "background command".to_owned());
            let kind = if item["monitor"] == true {
                "monitor"
            } else {
                "shell"
            };
            let mut work = json!({"kind": kind, "label": label, "id": id});
            if item["completionWake"] == "always" {
                work["awaited"] = json!(true);
            }
            Some(work)
        }
        "dynamic_tool" => {
            let monitor = item["input"].is_object() && item["input"]["persistent"] == true;
            let label = compact_label(&item["title"], MAX_LABEL_LENGTH)
                .or_else(|| compact_label(&item["toolName"], MAX_LABEL_LENGTH))
                .unwrap_or_else(|| "background tool".to_owned());
            Some(
                json!({"kind": if monitor { "monitor" } else { "task" }, "label": label, "id": id}),
            )
        }
        _ => None,
    }
}

/// `awaitingProviderThreadId`: native subagents run on child threads while their launching turn
/// awaits them.
pub fn awaiting_provider_thread_id(item: &Value, runs: &[Value]) -> Option<String> {
    let run_thread = runs
        .iter()
        .find(|run| run["id"] == item["runId"] && !item["runId"].is_null())
        .and_then(|run| str_field(run, "providerThreadId"));
    let own = str_field(item, "providerThreadId");
    if item["type"] == "subagent" && item["origin"] == "provider_native" {
        run_thread.or(own)
    } else {
        own.or(run_thread)
    }
    .map(str::to_owned)
}

/// `cancelledRosterTaskWork`.
pub fn cancelled_roster_task_work(task: &Value) -> Value {
    if let Some(parent) = str_field(task, "parentTaskId") {
        return json!({
            "kind": "subagent",
            "label": label_with_id(&task["description"], "background task", &format!(" (subagent {parent})")),
            "id": parent,
        });
    }
    let kind = match str_field(task, "kind") {
        Some("command") => "shell",
        Some("subagent") => "subagent",
        Some("monitor") => "monitor",
        _ => "task",
    };
    let task_id = str_field(task, "taskId").unwrap_or_default();
    let label = match compact_label(&task["description"], MAX_LABEL_LENGTH) {
        None => compact_label(&json!(task_id), MAX_LABEL_LENGTH),
        Some(description) => compact_label(
            &json!(format!("{description} (id {task_id})")),
            MAX_LABEL_LENGTH,
        ),
    }
    .unwrap_or_else(|| "background task".to_owned());
    let mut work = json!({"kind": kind, "label": label, "id": task_id});
    if task["awaited"] == true {
        work["awaited"] = json!(true);
    }
    work
}

/// `mergeRestartCancelledBackgroundWork`: entries keep their first record, by id or kind and label.
pub fn merge_work(current: &[Value], added: &[Value]) -> Vec<Value> {
    let identity = |entry: &Value| match str_field(entry, "id") {
        Some(id) => id.to_owned(),
        None => format!(
            "{}\u{0}{}",
            str_field(entry, "kind").unwrap_or_default(),
            str_field(entry, "label").unwrap_or_default()
        ),
    };
    let mut seen: HashSet<String> = current.iter().map(identity).collect();
    let mut merged = current.to_vec();
    for entry in added {
        if seen.insert(identity(entry)) {
            merged.push(entry.clone());
        }
    }
    merged
}

/// `neverStarted`: unstarted runs own no lost work, except prepared continuations.
pub fn never_started(run: &Value) -> bool {
    run["startedAt"].is_null() && run.get("restartContinuationOfRunId").is_none()
}

/// `latestStartedRun`: the run on a provider thread that last ran.
pub fn latest_started_run<'a>(runs: &'a [Value], provider_thread_id: &str) -> Option<&'a Value> {
    runs.iter()
        .filter(|run| {
            str_field(run, "providerThreadId") == Some(provider_thread_id)
                && !matches!(str_field(run, "status"), Some("queued" | "rolled_back"))
                && !never_started(run)
        })
        .fold(None, |latest: Option<&Value>, run| match latest {
            Some(latest) if !ran_after(run, latest) => Some(latest),
            _ => Some(run),
        })
}

const BACKGROUND_TYPES: &str = "('command_execution', 'dynamic_tool', 'subagent')";

pub fn is_app_owned_delegation(item: &Value) -> bool {
    item["type"] == "subagent"
        && item["origin"] == "app_owned"
        && (!item["childThreadId"].is_null() || item.get("remoteChild").is_some())
}

/// `writeReleasedWorkNote`: a provider that exited by itself records the work it lost on the run
/// that started it, and wakes that run.
pub fn lost_work(
    connection: &Connection,
    thread_id: &str,
    provider_thread_id: &str,
    tasks: &[Value],
) -> rusqlite::Result<(Vec<Event>, Vec<Effect>)> {
    if tasks.is_empty() {
        return Ok((Vec::new(), Vec::new()));
    }
    let work = tasks
        .iter()
        .map(|task| {
            (
                provider_thread_id.to_owned(),
                cancelled_roster_task_work(task),
            )
        })
        .collect();
    Ok(LostWork::load(connection, thread_id)?.wake(thread_id, work))
}

/// The background work a reconcile cut on one thread, by the provider thread that awaited it
/// (`cancelledBackgroundWork` in `reconcileProjection`).
pub struct LostWork {
    /// The runs `getRuntimeRecoveryProjection` reads, as they were before this pass.
    runs: Vec<Value>,
    provider_threads: Vec<Value>,
    work: Vec<(String, Vec<Value>)>,
    native_ids: HashSet<String>,
}

impl LostWork {
    pub fn load(connection: &Connection, thread_id: &str) -> rusqlite::Result<Self> {
        let rows = |sql: &str| -> rusqlite::Result<Vec<Value>> {
            let mut statement = connection.prepare(sql)?;
            let rows = statement.query_map([thread_id], |row| row.get::<_, String>(0))?;
            rows.map(|text| super::parse_payload(&text?)).collect()
        };
        let runs = rows(&format!(
            "SELECT payload_json FROM orchestration_v2_projection_runs AS run
             WHERE run.thread_id = ?1 AND (
               run.status IN ('queued', 'preparing', 'starting', 'running', 'waiting')
               OR run.run_id = (
                 SELECT latest.run_id FROM orchestration_v2_projection_runs AS latest
                 WHERE latest.thread_id = ?1 ORDER BY latest.ordinal DESC LIMIT 1
               )
               OR run.run_id IN (
                 SELECT (
                   SELECT ended.run_id FROM orchestration_v2_projection_runs AS ended
                   WHERE ended.thread_id = ?1
                     AND ended.provider_thread_id = roster.provider_thread_id
                     AND ended.status NOT IN
                       ('queued', 'preparing', 'starting', 'running', 'waiting', 'rolled_back')
                     AND NOT (
                       json_type(ended.payload_json, '$.startedAt') = 'null'
                       AND json_type(ended.payload_json, '$.restartContinuationOfRunId') IS NULL
                     )
                   ORDER BY ended.completed_at IS NULL DESC, ended.completed_at DESC,
                     ended.ordinal DESC
                   LIMIT 1
                 )
                 FROM orchestration_v2_projection_provider_threads AS roster
                 WHERE roster.thread_id = ?1
                   AND json_array_length(roster.payload_json, '$.pendingBackgroundTasks') > 0
               )
               OR run.run_id IN (
                 SELECT item.run_id FROM orchestration_v2_projection_turn_items AS item
                 WHERE item.thread_id = ?1 AND item.type IN {BACKGROUND_TYPES}
                   AND item.status IN ('pending', 'running', 'waiting')
                   AND item.run_id IS NOT NULL
               )
             )
             ORDER BY run.ordinal ASC"
        ))?;
        let provider_threads = super::thread::provider_threads(connection, thread_id)?;
        Ok(Self {
            runs,
            provider_threads,
            work: Vec::new(),
            native_ids: HashSet::new(),
        })
    }

    fn record(&mut self, provider_thread_id: Option<String>, work: Value) {
        let Some(provider_thread_id) = provider_thread_id else {
            return;
        };
        match self
            .work
            .iter_mut()
            .find(|(id, _)| *id == provider_thread_id)
        {
            Some((_, entries)) => entries.push(work),
            None => self.work.push((provider_thread_id, vec![work])),
        }
    }

    /// Counts runs whose prompt no provider accepted as never started (`rewindUnacceptedRuns`).
    pub fn rewind(&mut self, unaccepted: &HashSet<String>) {
        for run in &mut self.runs {
            if str_field(run, "id").is_some_and(|id| unaccepted.contains(id)) {
                run["status"] = json!("starting");
                run["startedAt"] = Value::Null;
            }
        }
    }

    pub fn runs(&self) -> &[Value] {
        &self.runs
    }

    /// Notes `work`, each with the provider thread that awaited it, and wakes the runs that
    /// started it.
    pub fn wake(
        &mut self,
        thread_id: &str,
        work: Vec<(String, Value)>,
    ) -> (Vec<Event>, Vec<Effect>) {
        for (provider_thread_id, work) in work {
            match self
                .work
                .iter_mut()
                .find(|(id, _)| *id == provider_thread_id)
            {
                Some((_, all)) => all.push(work),
                None => self.work.push((provider_thread_id, vec![work])),
            }
        }
        let mut events = self.note_events(thread_id, &crate::time::now_iso());
        let mut effects = Vec::new();
        for event in &mut events {
            event.cleanup = false;
            let run_id = str_field(&event.payload, "runId").unwrap_or_default();
            effects.push(Effect {
                id: format!("effect:restart-continuation:{run_id}"),
                command_id: format!("command:provider-exit-continuation:{run_id}"),
                thread_id: thread_id.to_owned(),
                request: json!({
                    "type": "provider-runtime.continue",
                    "sourceRunId": run_id,
                    "cause": "provider_exit",
                }),
            });
        }
        (events, effects)
    }

    /// `recordCancelledBackgroundItem`.
    pub fn record_item(&mut self, item: &Value) {
        if !matches!(
            str_field(item, "type"),
            Some("command_execution" | "dynamic_tool" | "subagent")
        ) {
            return;
        }
        let awaiting = awaiting_provider_thread_id(item, &self.runs);
        let own_thread = (str_field(item, "providerThreadId") != awaiting.as_deref())
            .then(|| {
                self.provider_threads
                    .iter()
                    .find(|candidate| candidate["id"] == item["providerThreadId"])
            })
            .flatten();
        let resume_id =
            own_thread.and_then(|thread| str_field(&thread["nativeThreadRef"], "nativeId"));
        let Some(work) = cancelled_turn_item_work(item, resume_id) else {
            return;
        };
        let native_id = str_field(&item["nativeItemRef"], "nativeId").map(str::to_owned);
        // The roster lists this shell too, by its own id or the item's: record it once, keeping its wait.
        let roster_task = native_id
            .as_ref()
            .filter(|_| item["type"] == "command_execution")
            .and_then(|native| {
                self.provider_threads
                    .iter()
                    .find(|candidate| str_field(candidate, "id") == awaiting.as_deref())?
                    ["pendingBackgroundTasks"]
                    .as_array()?
                    .iter()
                    .find(|task| task["taskId"] == *native || task["nativeItemId"] == *native)
                    .cloned()
            });
        let mut work = work;
        if roster_task
            .as_ref()
            .is_some_and(|task| task["awaited"] == true)
        {
            work["awaited"] = json!(true);
        }
        self.record(awaiting, work);
        if let Some(native) = native_id {
            self.native_ids.insert(native);
        }
        if let Some(task_id) = roster_task
            .as_ref()
            .and_then(|task| str_field(task, "taskId"))
        {
            self.native_ids.insert(task_id.to_owned());
        }
    }

    /// A provider thread's roster, for a thread no node owns; shells already recorded and the
    /// shells a recorded subagent started are covered.
    pub fn record_roster(&mut self, provider_thread: &Value) {
        if !provider_thread["ownerNodeId"].is_null() {
            return;
        }
        let id = str_field(provider_thread, "id").map(str::to_owned);
        for task in provider_thread["pendingBackgroundTasks"]
            .as_array()
            .into_iter()
            .flatten()
        {
            let task_id = str_field(task, "taskId").unwrap_or_default().to_owned();
            let parent_recorded = str_field(task, "parentTaskId")
                .is_some_and(|parent| self.native_ids.contains(parent));
            if self.native_ids.contains(&task_id) || parent_recorded {
                continue;
            }
            self.native_ids.insert(task_id);
            self.record(id.clone(), cancelled_roster_task_work(task));
        }
    }

    /// Background tool calls left open outside the runs this pass cut: each is cancelled with its
    /// node, and recorded.
    pub fn cancel_stale_items(
        &mut self,
        connection: &Connection,
        thread_id: &str,
        cut_runs: &HashSet<String>,
        now: &str,
    ) -> rusqlite::Result<Vec<Event>> {
        let items: Vec<Value> = {
            let mut statement = connection.prepare(&format!(
                "SELECT payload_json FROM orchestration_v2_projection_turn_items
                 WHERE thread_id = ?1 AND type IN {BACKGROUND_TYPES}
                   AND status IN ('pending', 'running', 'waiting')
                 ORDER BY ordinal ASC, turn_item_id ASC"
            ))?;
            let rows = statement.query_map([thread_id], |row| row.get::<_, String>(0))?;
            rows.map(|text| super::parse_payload(&text?))
                .collect::<rusqlite::Result<_>>()?
        };
        let mut events = Vec::new();
        let mut cancelled_nodes: HashSet<String> = HashSet::new();
        for item in items {
            if str_field(&item, "runId").is_some_and(|run| cut_runs.contains(run))
                || is_app_owned_delegation(&item)
            {
                continue;
            }
            let instance = self.stale_item_instance(connection, thread_id, &item)?;
            self.record_item(&item);
            let run_id = str_field(&item, "runId").map(str::to_owned);
            let node_id = str_field(&item, "nodeId").map(str::to_owned);
            let mut cancelled = item;
            if cancelled.get("streaming").is_some() {
                cancelled["streaming"] = json!(false);
            }
            cancelled["status"] = json!("cancelled");
            cancelled["completedAt"] = json!(now);
            cancelled["updatedAt"] = json!(now);
            let tag = |event: Event, node: Option<&str>| {
                event
                    .run(run_id.as_deref())
                    .node(node)
                    .instance(instance.as_deref())
                    .cleanup()
            };
            events.push(tag(
                Event::new(thread_id, "turn-item.updated", now, cancelled),
                node_id.as_deref(),
            ));
            let Some(node_id) = node_id else { continue };
            let node = super::sink::read_payload(
                connection,
                "orchestration_v2_projection_nodes",
                "node_id",
                &node_id,
            )?
            .filter(|node| {
                matches!(
                    str_field(node, "status"),
                    Some("pending" | "running" | "waiting")
                )
            });
            if let Some(mut node) = node
                && cancelled_nodes.insert(node_id.clone())
            {
                node["status"] = json!("cancelled");
                node["completedAt"] = json!(now);
                events.push(tag(
                    Event::new(thread_id, "node.updated", now, node),
                    Some(&node_id),
                ));
            }
        }
        Ok(events)
    }

    /// `resolveStaleBackgroundItemProviderInstanceId`.
    fn stale_item_instance(
        &self,
        connection: &Connection,
        thread_id: &str,
        item: &Value,
    ) -> rusqlite::Result<Option<String>> {
        if let Some(run_id) = str_field(item, "runId")
            && let Some(run) = self
                .runs
                .iter()
                .find(|run| str_field(run, "id") == Some(run_id))
        {
            return Ok(str_field(run, "providerInstanceId").map(str::to_owned));
        }
        if item["type"] == "subagent" {
            return Ok(str_field(item, "providerInstanceId").map(str::to_owned));
        }
        if let Some(own) = str_field(item, "providerThreadId")
            && let Some(thread) = self
                .provider_threads
                .iter()
                .find(|candidate| str_field(candidate, "id") == Some(own))
        {
            return Ok(str_field(thread, "providerInstanceId").map(str::to_owned));
        }
        if let Some(first) = self.provider_threads.first() {
            return Ok(str_field(first, "providerInstanceId").map(str::to_owned));
        }
        let thread = super::sink::read_payload(
            connection,
            "orchestration_v2_projection_threads",
            "thread_id",
            thread_id,
        )?;
        Ok(thread.and_then(|thread| str_field(&thread, "providerInstanceId").map(str::to_owned)))
    }

    /// `run.background-work-cancelled` on the run that last ran on each provider thread: kept
    /// apart from the run snapshot so a stale snapshot cannot overwrite later lifecycle changes.
    pub fn note_events(&self, thread_id: &str, now: &str) -> Vec<Event> {
        self.work
            .iter()
            .filter_map(|(provider_thread_id, work)| {
                let run = latest_started_run(&self.runs, provider_thread_id)?;
                let recorded = run["restartCancelledBackgroundWork"]
                    .as_array()
                    .cloned()
                    .unwrap_or_default();
                let run_id = str_field(run, "id")?;
                Some(
                    Event::new(
                        thread_id,
                        "run.background-work-cancelled",
                        now,
                        json!({
                            "runId": run_id,
                            "restartCancelledBackgroundWork": merge_work(&recorded, work),
                        }),
                    )
                    .run(Some(run_id))
                    .instance(str_field(run, "providerInstanceId"))
                    .cleanup(),
                )
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn labels_stay_bounded_and_keep_their_id() {
        let long = "x ".repeat(200);
        let work = cancelled_roster_task_work(
            &json!({"taskId": "t1", "kind": "command", "description": long}),
        );
        let label = work["label"].as_str().unwrap();
        assert_eq!(label.encode_utf16().count(), MAX_LABEL_LENGTH);
        assert!(label.ends_with('…'));
        let merged = merge_work(
            &[json!({"id": "a", "kind": "shell", "label": "ls"})],
            &[
                json!({"id": "a", "kind": "shell", "label": "other"}),
                json!({"id": "b", "kind": "task", "label": "t"}),
            ],
        );
        assert_eq!(merged.len(), 2);
    }
}
