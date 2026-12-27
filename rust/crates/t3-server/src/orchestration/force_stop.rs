//! Force stop (`ThreadManagementService.forceStopThread`) and the `thread.background-work.settle`
//! decider it dispatches (`Orchestrator.dispatchBackgroundWorkSettle`).

use std::collections::{HashMap, HashSet};

use rusqlite::Connection;
use serde_json::{Value, json};

use super::commands::{self, checkpoint_capture_effect};
use super::delegation::payloads;
use super::engine::{OwnedCommand, Plan, Refusal};
use super::ids;
use super::runtime::Orchestrator;
use super::sink::{Event, read_payload};
use super::{or_null, str_field};

pub const FORCE_STOP_REASON: &str = "Force stopped by user";
const RUN_STOPPED_BY_PROVIDER_REASON: &str = "Stopped by the provider";

fn sql(error: rusqlite::Error) -> Refusal {
    Refusal(error.to_string())
}

fn status(value: &Value) -> &str {
    str_field(value, "status").unwrap_or_default()
}

/// `isLiveRun`: waiting runs only drain post-terminal output.
fn is_live_run(run: &Value) -> bool {
    matches!(status(run), "preparing" | "starting" | "running")
}

/// `isActiveRun`.
fn is_active_run(run: &Value) -> bool {
    matches!(
        status(run),
        "preparing" | "starting" | "running" | "waiting"
    )
}

fn work_active(value: &Value) -> bool {
    matches!(status(value), "pending" | "running" | "waiting")
}

fn ordinal(value: &Value) -> i64 {
    value["ordinal"].as_i64().unwrap_or(0)
}

fn thread_rows(
    connection: &Connection,
    table: &str,
    thread_id: &str,
) -> Result<Vec<Value>, Refusal> {
    payloads(
        connection,
        &format!("SELECT payload_json FROM {table} WHERE thread_id = ?1"),
        thread_id,
    )
}

/// `thread.background-work.settle` for a stopped provider turn: settles its run when nothing
/// ended it (`settleInterruptedRun`), then ends the background work it left
/// (`settleBackgroundWork`). `live` holds the live provider session ids.
pub fn decide_background_work_settle(
    connection: &Connection,
    thread_id: &str,
    provider_thread_id: Option<&str>,
    provider_turn_id: &str,
    reason: Option<&str>,
    live: &HashSet<String>,
) -> Result<Plan, Refusal> {
    let mut plan = Plan::default();
    let Some(provider_turn) = read_payload(
        connection,
        "orchestration_v2_projection_provider_turns",
        "provider_turn_id",
        provider_turn_id,
    )
    .map_err(sql)?
    else {
        return Ok(plan);
    };
    let Some(attempt_id) = str_field(&provider_turn, "runAttemptId") else {
        return Ok(plan);
    };
    let Some(attempt) = read_payload(
        connection,
        "orchestration_v2_projection_run_attempts",
        "attempt_id",
        attempt_id,
    )
    .map_err(sql)?
    else {
        return Ok(plan);
    };
    let runs = thread_rows(connection, "orchestration_v2_projection_runs", thread_id)?;
    let run_id = str_field(&attempt, "runId").unwrap_or_default();
    let Some(stopped) = runs.iter().find(|run| str_field(run, "id") == Some(run_id)) else {
        return Ok(plan);
    };
    if is_live_run(stopped) && str_field(stopped, "activeAttemptId") != Some(attempt_id) {
        return Ok(plan);
    }
    let provider_threads = super::thread::provider_threads(connection, thread_id).map_err(sql)?;
    let turn_items = payloads(
        connection,
        "SELECT payload_json FROM orchestration_v2_projection_turn_items
         WHERE thread_id = ?1
           AND json_extract(payload_json, '$.type') IN
             ('command_execution', 'dynamic_tool', 'subagent', 'assistant_message', 'reasoning')
           AND json_extract(payload_json, '$.status') IN ('pending', 'running', 'waiting')
         ORDER BY ordinal",
        thread_id,
    )?;
    let now = crate::time::now_iso();
    if status(stopped) == "running" {
        settle_interrupted_run(
            connection,
            &mut plan,
            thread_id,
            stopped,
            &attempt,
            &provider_turn,
            &provider_threads,
            &turn_items,
            reason,
            &now,
        )?;
    }
    // A new turn may have started since Stop; its work is not this Stop's.
    if runs
        .iter()
        .any(|run| str_field(run, "id") != Some(run_id) && is_live_run(run))
    {
        return Ok(plan);
    }
    settle_background_work(
        connection,
        &mut plan,
        thread_id,
        &runs,
        &provider_threads,
        &turn_items,
        provider_thread_id,
        ordinal(stopped),
        live,
        &now,
    )?;
    Ok(plan)
}

/// The settle that follows a delivered Stop: work a finished turn left running.
pub fn settle_after_interrupt(
    connection: &Connection,
    thread_id: &str,
    provider_thread_id: Option<&str>,
    provider_turn_id: &str,
    live: &HashSet<String>,
) -> Result<Plan, Refusal> {
    let ending = thread_rows(connection, "orchestration_v2_projection_runs", thread_id)?
        .iter()
        .any(is_live_run);
    if ending {
        return Ok(Plan::default());
    }
    decide_background_work_settle(
        connection,
        thread_id,
        provider_thread_id,
        provider_turn_id,
        None,
        live,
    )
}

#[allow(clippy::too_many_arguments)]
fn settle_interrupted_run(
    connection: &Connection,
    plan: &mut Plan,
    thread_id: &str,
    run: &Value,
    attempt: &Value,
    provider_turn: &Value,
    provider_threads: &[Value],
    turn_items: &[Value],
    reason: Option<&str>,
    now: &str,
) -> Result<(), Refusal> {
    let run_id = str_field(run, "id").unwrap_or_default();
    let attempt_id = str_field(attempt, "id").unwrap_or_default();
    let Some(root_id) = str_field(run, "rootNodeId") else {
        return Ok(());
    };
    let Some(root) = read_payload(
        connection,
        "orchestration_v2_projection_nodes",
        "node_id",
        root_id,
    )
    .map_err(sql)?
    else {
        return Ok(());
    };
    if str_field(run, "activeAttemptId") != Some(attempt_id)
        || status(run) != "running"
        || status(attempt) == "pending"
    {
        return Ok(());
    }
    let instance = str_field(run, "providerInstanceId");
    let tag = |event: Event, node: Option<&str>| {
        event
            .run(Some(run_id))
            .node(node.or(Some(root_id)))
            .instance(instance)
    };
    let mut push = |kind: &'static str, node: Option<&str>, payload: Value| {
        plan.events
            .push(tag(Event::new(thread_id, kind, now, payload), node));
    };
    if status(provider_turn) == "running" {
        let mut turn = provider_turn.clone();
        turn["status"] = json!("interrupted");
        turn["completedAt"] = json!(now);
        push("provider-turn.updated", None, turn);
    }
    if status(attempt) == "running" {
        let mut attempt = attempt.clone();
        attempt["status"] = json!("interrupted");
        attempt["completedAt"] = json!(now);
        push("run-attempt.updated", None, attempt);
    }
    let provider_thread = provider_threads
        .iter()
        .find(|thread| str_field(thread, "id") == str_field(provider_turn, "providerThreadId"));
    if let Some(provider_thread) = provider_thread
        && status(provider_thread) == "active"
        && provider_thread["lastRunOrdinal"].as_i64() == Some(ordinal(run))
    {
        let mut idle = provider_thread.clone();
        idle["status"] = json!("idle");
        idle["updatedAt"] = json!(now);
        push("provider-thread.updated", None, idle);
    }
    let messages = payloads(
        connection,
        "SELECT payload_json FROM orchestration_v2_projection_messages WHERE run_id = ?1
           AND json_extract(payload_json, '$.role') = 'assistant'",
        run_id,
    )?;
    for message in messages.into_iter().filter(|m| m["streaming"] == true) {
        let node = str_field(&message, "nodeId").map(str::to_owned);
        let mut message = message;
        message["streaming"] = json!(false);
        message["updatedAt"] = json!(now);
        push("message.updated", node.as_deref(), message);
    }
    // `cascadeTerminalizeRunOwnedSubagents` with status `interrupted`.
    let subagents = super::delegation::subagents(connection, thread_id)?;
    let delegated: HashSet<&str> = subagents
        .iter()
        .filter(|task| str_field(task, "origin") == Some("app_owned"))
        .filter_map(|task| str_field(task, "id"))
        .collect();
    let nodes = payloads(
        connection,
        "SELECT payload_json FROM orchestration_v2_projection_nodes WHERE run_id = ?1",
        run_id,
    )?;
    let mut ended = Vec::new();
    for task in subagents.iter().filter(|task| {
        str_field(task, "runId") == Some(run_id)
            && str_field(task, "origin") != Some("app_owned")
            && work_active(task)
    }) {
        let mut task = task.clone();
        let id = str_field(&task, "id").map(str::to_owned);
        task["status"] = json!("interrupted");
        task["completedAt"] = json!(now);
        task["updatedAt"] = json!(now);
        let driver = str_field(&task, "driver").map(str::to_owned);
        let event = tag(
            Event::new(thread_id, "subagent.updated", now, task),
            id.as_deref(),
        )
        .driver(driver.as_deref());
        ended.push(event);
    }
    for node in nodes.iter().filter(|node| {
        work_active(node) && !delegated.contains(str_field(node, "id").unwrap_or_default())
    }) {
        let id = str_field(node, "id").map(str::to_owned);
        let mut node = node.clone();
        node["status"] = json!("interrupted");
        node["completedAt"] = json!(now);
        ended.push(tag(
            Event::new(thread_id, "node.updated", now, node),
            id.as_deref(),
        ));
    }
    let request_cards = payloads(
        connection,
        "SELECT payload_json FROM orchestration_v2_projection_turn_items WHERE run_id = ?1
           AND json_extract(payload_json, '$.type') IN ('approval_request', 'user_input_request')
           AND json_extract(payload_json, '$.status') = 'waiting'
         ORDER BY ordinal",
        run_id,
    )?;
    let open_items = turn_items
        .iter()
        .filter(|item| {
            str_field(item, "runId") == Some(run_id)
                && matches!(
                    str_field(item, "type"),
                    Some("assistant_message" | "reasoning")
                )
        })
        .chain(request_cards.iter());
    for item in open_items.filter(|item| work_active(item)) {
        let node = str_field(item, "nodeId").map(str::to_owned);
        let mut item = item.clone();
        if item.get("streaming").is_some() {
            item["streaming"] = json!(false);
        }
        item["status"] = json!("interrupted");
        item["completedAt"] = json!(now);
        item["updatedAt"] = json!(now);
        ended.push(tag(
            Event::new(thread_id, "turn-item.updated", now, item),
            node.as_deref(),
        ));
    }
    plan.events.extend(ended);
    let node_ids: HashSet<&str> = nodes
        .iter()
        .filter_map(|node| str_field(node, "id"))
        .collect();
    let requests = payloads(
        connection,
        "SELECT payload_json FROM orchestration_v2_projection_runtime_requests
         WHERE thread_id = ?1 AND json_extract(payload_json, '$.status') = 'pending'",
        thread_id,
    )?;
    for request in requests {
        let Some(node) = str_field(&request, "nodeId")
            .filter(|node| node_ids.contains(node))
            .map(str::to_owned)
        else {
            continue;
        };
        let mut request = request;
        request["status"] = json!("cancelled");
        request["resolvedAt"] = json!(now);
        request["responseCapability"] =
            json!({"type": "not_resumable", "reason": "The run was interrupted."});
        plan.events.push(tag(
            Event::new(thread_id, "runtime-request.updated", now, request),
            Some(&node),
        ));
    }
    if let Some(provider_thread) = provider_thread {
        let message = match reason {
            Some(reason) => reason.to_owned(),
            None => read_payload(
                connection,
                "orchestration_v2_projection_turn_items",
                "turn_item_id",
                &ids::run_signal_item(run_id, "interrupt-request"),
            )
            .map_err(sql)?
            .and_then(|item| str_field(&item, "message").map(str::to_owned))
            .unwrap_or_else(|| RUN_STOPPED_BY_PROVIDER_REASON.to_owned()),
        };
        plan.events.push(tag(
            Event::new(
                thread_id,
                "turn-item.updated",
                now,
                json!({
                    "id": ids::run_signal_item(run_id, "interrupt-result"),
                    "threadId": thread_id,
                    "runId": run_id,
                    "nodeId": root_id,
                    "providerThreadId": provider_thread["id"],
                    "providerTurnId": or_null(&root, "providerTurnId"),
                    "nativeItemRef": null,
                    "parentItemId": ids::run_signal_item(run_id, "interrupt-request"),
                    "ordinal": ordinal(run) * 100 + 98,
                    "status": "interrupted",
                    "title": "Interrupted",
                    "startedAt": now,
                    "completedAt": now,
                    "updatedAt": now,
                    "type": "run_interrupt_result",
                    "message": message,
                }),
            ),
            None,
        ));
    }
    let mut settled = run.clone();
    if let Value::Object(fields) = &mut settled {
        fields.remove("delegatedCompletion");
    }
    settled["status"] = json!("interrupted");
    settled["completedAt"] = json!(now);
    plan.events.push(tag(
        Event::new(thread_id, "run.updated", now, settled),
        None,
    ));
    if let Some(scope_id) = str_field(&root, "checkpointScopeId") {
        plan.effects
            .push(checkpoint_capture_effect(thread_id, run_id, scope_id));
    }
    Ok(())
}

/// Ends records of native subagents (`endOrphanedNativeSubagent`) and of the turns their child
/// threads show (`endRunlessRootTurns`), each at most once.
pub(super) struct SubagentEnding<'a> {
    connection: &'a Connection,
    status: &'static str,
    now: &'a str,
    written: HashSet<(&'static str, String)>,
    pub(super) events: Vec<Event>,
}

impl<'a> SubagentEnding<'a> {
    /// `emitted`: events of the same decision, whose records are ended already.
    pub(super) fn new(
        connection: &'a Connection,
        status: &'static str,
        now: &'a str,
        emitted: &[Event],
    ) -> Self {
        Self {
            connection,
            status,
            now,
            written: emitted
                .iter()
                .filter_map(|event| Some((event.kind, str_field(&event.payload, "id")?.to_owned())))
                .collect(),
            events: Vec::new(),
        }
    }

    fn push(
        &mut self,
        thread: &str,
        kind: &'static str,
        value: &Value,
        tag: impl FnOnce(Event) -> Event,
    ) {
        let id = str_field(value, "id").unwrap_or_default().to_owned();
        if !work_active(value) || !self.written.insert((kind, id)) {
            return;
        }
        let mut ended = value.clone();
        ended["status"] = json!(self.status);
        ended["completedAt"] = json!(self.now);
        if ended.get("updatedAt").is_some() {
            ended["updatedAt"] = json!(self.now);
        }
        if ended.get("streaming").is_some() {
            ended["streaming"] = json!(false);
        }
        self.events
            .push(tag(Event::new(thread, kind, self.now, ended)));
    }

    /// The subagent, its node and, when given, its item.
    pub(super) fn subagent(
        &mut self,
        subagent: &Value,
        item: Option<&Value>,
    ) -> Result<(), Refusal> {
        let id = str_field(subagent, "id").unwrap_or_default();
        let thread = str_field(subagent, "threadId").unwrap_or_default();
        let tag = |event: Event| {
            event
                .run(str_field(subagent, "runId"))
                .node(Some(id))
                .instance(str_field(subagent, "providerInstanceId"))
        };
        self.push(thread, "subagent.updated", subagent, |event| {
            tag(event).driver(str_field(subagent, "driver"))
        });
        let node = read_payload(
            self.connection,
            "orchestration_v2_projection_nodes",
            "node_id",
            id,
        )
        .map_err(sql)?;
        if let Some(node) = node {
            self.push(thread, "node.updated", &node, tag);
        }
        if let Some(item) = item {
            self.push(thread, "turn-item.updated", item, tag);
        }
        Ok(())
    }

    /// The turns of a thread that no run owns, with what they still show open.
    pub(super) fn runless_turns(
        &mut self,
        thread_id: &str,
        instance: Option<&str>,
    ) -> Result<(), Refusal> {
        let roots: Vec<Value> = payloads(
            self.connection,
            "SELECT payload_json FROM orchestration_v2_projection_nodes
             WHERE thread_id = ?1 AND run_id IS NULL AND kind = 'root_turn'
               AND status IN ('pending', 'running', 'waiting')",
            thread_id,
        )?;
        if roots.is_empty() {
            return Ok(());
        }
        let items = runless_items(self.connection, thread_id)?;
        let turns = thread_rows(
            self.connection,
            "orchestration_v2_projection_provider_turns",
            thread_id,
        )?;
        for node in roots {
            let node_id = str_field(&node, "id").unwrap_or_default();
            let on_node = |row: &&Value| str_field(row, "nodeId") == Some(node_id);
            let tag = |event: Event| event.node(Some(node_id)).instance(instance);
            self.push(thread_id, "node.updated", &node, tag);
            for item in items.iter().filter(on_node) {
                self.push(thread_id, "turn-item.updated", item, tag);
            }
            for turn in turns
                .iter()
                .filter(on_node)
                .filter(|turn| turn["runAttemptId"].is_null())
            {
                self.push(thread_id, "provider-turn.updated", turn, tag);
            }
        }
        Ok(())
    }
}

fn runless_items(connection: &Connection, thread_id: &str) -> Result<Vec<Value>, Refusal> {
    payloads(
        connection,
        "SELECT payload_json FROM orchestration_v2_projection_turn_items
         WHERE thread_id = ?1 AND run_id IS NULL
           AND status IN ('pending', 'running', 'waiting')
         ORDER BY ordinal",
        thread_id,
    )
}

/// `endNativeSubagentTrees`: native subagents that died with their process, with the turns their
/// child threads show and the subagents those started.
pub(super) fn end_native_subagents(
    connection: &Connection,
    events: &mut Vec<Event>,
    dying: Vec<String>,
    now: &str,
) -> Result<(), Refusal> {
    let mut ending = SubagentEnding::new(connection, "interrupted", now, events);
    let mut dying = std::collections::VecDeque::from(dying);
    let mut children: HashSet<String> = HashSet::new();
    while let Some(id) = dying.pop_front() {
        let Some(subagent) = read_payload(
            connection,
            "orchestration_v2_projection_subagents",
            "subagent_id",
            &id,
        )
        .map_err(sql)?
        .filter(|subagent| str_field(subagent, "origin") == Some("provider_native")) else {
            continue;
        };
        ending.subagent(&subagent, None)?;
        let Some(child) = str_field(&subagent, "childThreadId") else {
            continue;
        };
        if !children.insert(child.to_owned()) {
            continue;
        }
        ending.runless_turns(child, str_field(&subagent, "providerInstanceId"))?;
        dying.extend(
            runless_items(connection, child)?
                .iter()
                .filter(|item| str_field(item, "type") == Some("subagent"))
                .filter_map(|item| str_field(item, "subagentId").map(str::to_owned)),
        );
        dying.extend(
            thread_rows(connection, "orchestration_v2_projection_subagents", child)?
                .iter()
                .filter(|nested| {
                    str_field(nested, "origin") == Some("provider_native")
                        && nested["runId"].is_null()
                })
                .filter_map(|nested| str_field(nested, "id").map(str::to_owned)),
        );
    }
    events.append(&mut ending.events);
    Ok(())
}

/// Native subagents whose record lost its end: active, with no live item left.
pub fn end_stale_subagents(
    connection: &Connection,
    thread_id: &str,
    events: &mut Vec<Event>,
    now: &str,
) -> Result<(), Refusal> {
    let shown: HashSet<String> = payloads(
        connection,
        "SELECT payload_json FROM orchestration_v2_projection_turn_items
         WHERE thread_id = ?1 AND type = 'subagent' AND status IN ('pending', 'running', 'waiting')",
        thread_id,
    )?
    .iter()
    .filter_map(|item| str_field(item, "subagentId").map(str::to_owned))
    .collect();
    let stale = super::delegation::subagents(connection, thread_id)?
        .iter()
        .filter(|task| {
            str_field(task, "origin") == Some("provider_native")
                && !task["runId"].is_null()
                && work_active(task)
        })
        .filter_map(|task| str_field(task, "id").map(str::to_owned))
        .filter(|id| !shown.contains(id))
        .collect();
    end_native_subagents(connection, events, stale, now)
}

/// `thread.interrupt.unresponsive`: marks the Stop the agent did not follow.
pub fn decide_interrupt_unresponsive(
    connection: &Connection,
    thread_id: &str,
    provider_turn_id: &str,
) -> Result<Plan, Refusal> {
    let attempt = read_payload(
        connection,
        "orchestration_v2_projection_provider_turns",
        "provider_turn_id",
        provider_turn_id,
    )
    .map_err(sql)?
    .and_then(|turn| str_field(&turn, "runAttemptId").map(str::to_owned));
    let runs = super::mutations::runs(connection, thread_id)?;
    let Some(run) = runs
        .iter()
        .find(|run| attempt.is_some() && str_field(run, "activeAttemptId") == attempt.as_deref())
    else {
        return Ok(Plan::default());
    };
    let run_id = str_field(run, "id").unwrap_or_default();
    let signal = |kind: &str| {
        read_payload(
            connection,
            "orchestration_v2_projection_turn_items",
            "turn_item_id",
            &ids::run_signal_item(run_id, kind),
        )
        .map_err(sql)
    };
    // An agent that stopped late already wrote the result; it needs no Force stop.
    if signal("interrupt-result")?.is_some() {
        return Ok(Plan::default());
    }
    let Some(mut request) =
        signal("interrupt-request")?.filter(|request| request["unresponsiveAt"].is_null())
    else {
        return Ok(Plan::default());
    };
    let now = crate::time::now_iso();
    request["unresponsiveAt"] = json!(now);
    request["updatedAt"] = json!(now);
    let node = str_field(&request, "nodeId").map(str::to_owned);
    Ok(Plan {
        events: vec![
            Event::new(thread_id, "turn-item.updated", &now, request)
                .run(Some(run_id))
                .node(node.as_deref())
                .instance(str_field(run, "providerInstanceId")),
        ],
        effects: Vec::new(),
    })
}

/// `settleBackgroundWork`: background tool calls, subagents and rosters the stopped process held.
#[allow(clippy::too_many_arguments)]
fn settle_background_work(
    connection: &Connection,
    plan: &mut Plan,
    thread_id: &str,
    runs: &[Value],
    provider_threads: &[Value],
    turn_items: &[Value],
    stopped_provider_thread_id: Option<&str>,
    through: i64,
    live: &HashSet<String>,
    now: &str,
) -> Result<(), Refusal> {
    let run_ordinals: HashMap<&str, i64> = runs
        .iter()
        .filter_map(|run| Some((str_field(run, "id")?, ordinal(run))))
        .collect();
    let rolled_back: HashSet<&str> = runs
        .iter()
        .filter(|run| status(run) == "rolled_back")
        .filter_map(|run| str_field(run, "id"))
        .collect();
    let has_live_session = |provider_thread_id: &str| {
        provider_threads
            .iter()
            .find(|thread| str_field(thread, "id") == Some(provider_thread_id))
            .and_then(|thread| str_field(thread, "providerSessionId"))
            .is_some_and(|session| live.contains(session))
    };
    for item in turn_items.iter().filter(|item| {
        matches!(
            str_field(item, "type"),
            Some("command_execution" | "dynamic_tool" | "subagent")
        ) && work_active(item)
            && !(str_field(item, "type") == Some("dynamic_tool")
                && item["input"]["persistent"] == true)
            && str_field(item, "runId").is_none_or(|run| !rolled_back.contains(run))
    }) {
        let run_id = str_field(item, "runId");
        if run_id
            .and_then(|run| run_ordinals.get(run))
            .is_some_and(|ordinal| *ordinal > through)
        {
            continue;
        }
        if let Some(provider_thread_id) = str_field(item, "providerThreadId")
            && Some(provider_thread_id) != stopped_provider_thread_id
            && has_live_session(provider_thread_id)
        {
            continue;
        }
        let instance = run_id
            .and_then(|id| runs.iter().find(|run| str_field(run, "id") == Some(id)))
            .and_then(|run| str_field(run, "providerInstanceId"));
        let mut ended = item.clone();
        ended["status"] = json!("interrupted");
        ended["completedAt"] = json!(now);
        ended["updatedAt"] = json!(now);
        plan.events.push(
            Event::new(thread_id, "turn-item.updated", now, ended)
                .run(run_id)
                .node(str_field(item, "nodeId"))
                .instance(instance),
        );
        if str_field(item, "type") == Some("subagent")
            && let Some(subagent) = str_field(item, "subagentId")
        {
            end_native_subagents(connection, &mut plan.events, vec![subagent.to_owned()], now)?;
        }
    }
    for provider_thread in provider_threads {
        if provider_thread["pendingBackgroundTasks"]
            .as_array()
            .is_none_or(Vec::is_empty)
        {
            continue;
        }
        let id = str_field(provider_thread, "id").unwrap_or_default();
        // The stopped thread's adapter cannot report surviving work here.
        if Some(id) != stopped_provider_thread_id && has_live_session(id) {
            continue;
        }
        let mut cleared = provider_thread.clone();
        if status(provider_thread) == "active"
            && provider_thread["lastRunOrdinal"]
                .as_i64()
                .is_some_and(|last| last <= through)
        {
            cleared["status"] = json!("idle");
        }
        cleared["pendingBackgroundTasks"] = json!([]);
        cleared["updatedAt"] = json!(now);
        plan.events.push(
            Event::new(thread_id, "provider-thread.updated", now, cleared)
                .driver(str_field(provider_thread, "driver"))
                .instance(str_field(provider_thread, "providerInstanceId")),
        );
    }
    Ok(())
}

pub enum ForceStopError {
    Superseded,
    NotFound,
    Failed,
}

impl ForceStopError {
    pub fn message(&self) -> &'static str {
        match self {
            Self::Superseded => "A new turn started, so nothing was force stopped.",
            Self::NotFound | Self::Failed => "Failed to force stop the agent.",
        }
    }
}

struct Target {
    provider_threads: Vec<Value>,
    target: Option<Value>,
    provider_turn: Option<Value>,
}

/// `OrchestrationV2StopWorkflowError.reason`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StopWorkflowError {
    NotRunning,
    Unsupported,
    Unavailable,
    StopFailed,
}

impl StopWorkflowError {
    pub fn reason(self) -> &'static str {
        match self {
            Self::NotRunning => "not-running",
            Self::Unsupported => "unsupported",
            Self::Unavailable => "unavailable",
            Self::StopFailed => "stop-failed",
        }
    }

    pub fn message(self) -> &'static str {
        match self {
            Self::NotRunning => "This workflow is no longer running.",
            Self::Unsupported => "This provider cannot stop a workflow.",
            Self::Unavailable => "This workflow has no live provider task.",
            Self::StopFailed => "Failed to stop the workflow.",
        }
    }
}

/// `ThreadManagementService.stopWorkflow`.
pub async fn stop_workflow(
    orchestrator: &Orchestrator,
    thread_id: &str,
    subagent_id: &str,
) -> Result<(), StopWorkflowError> {
    type Records = (Value, Vec<Value>, Vec<Value>, Vec<Value>);
    let lock = orchestrator.engine.thread_lock(thread_id);
    let _guard = lock.lock().await;
    let id = thread_id.to_owned();
    let (thread, subagents, runs, provider_threads): Records = orchestrator
        .engine
        .read(move |connection| -> rusqlite::Result<Option<Records>> {
            let Some(thread) = read_payload(
                connection,
                "orchestration_v2_projection_threads",
                "thread_id",
                &id,
            )?
            else {
                return Ok(None);
            };
            let load = |table: &str| {
                thread_rows(connection, table, &id)
                    .map_err(|error| rusqlite::Error::InvalidParameterName(error.0))
            };
            Ok(Some((
                thread,
                load("orchestration_v2_projection_subagents")?,
                load("orchestration_v2_projection_runs")?,
                super::thread::provider_threads(connection, &id)?,
            )))
        })
        .await
        .ok()
        .flatten()
        .ok_or(StopWorkflowError::Unavailable)?;
    if !thread["deletedAt"].is_null() {
        return Err(StopWorkflowError::Unavailable);
    }
    let task = subagents
        .iter()
        .find(|task| str_field(task, "id") == Some(subagent_id))
        .filter(|task| {
            str_field(task, "threadId") == Some(thread_id)
                && !task["workflow"].is_null()
                && status(task) == "running"
        })
        .ok_or(StopWorkflowError::NotRunning)?;
    if str_field(task, "origin") != Some("provider_native")
        || str_field(task, "driver") != Some("claudeAgent")
    {
        return Err(StopWorkflowError::Unsupported);
    }
    let provider_thread_id = str_field(task, "providerThreadId").or_else(|| {
        runs.iter()
            .find(|run| str_field(run, "id") == str_field(task, "runId"))
            .and_then(|run| str_field(run, "providerThreadId"))
    });
    let session = provider_threads
        .iter()
        .find(|candidate| {
            provider_thread_id.is_some()
                && str_field(candidate, "id") == provider_thread_id
                && str_field(candidate, "appThreadId") == Some(thread_id)
                && str_field(candidate, "providerInstanceId")
                    == str_field(task, "providerInstanceId")
                && str_field(candidate, "driver") == str_field(task, "driver")
        })
        .and_then(|candidate| str_field(candidate, "providerSessionId"));
    let task_id = task["nativeTaskRef"]["nativeId"]
        .as_str()
        .unwrap_or_default();
    let Some(session) = session.filter(|_| !task_id.is_empty()) else {
        return Err(StopWorkflowError::Unavailable);
    };
    match orchestrator.providers.stop_workflow(session, task_id).await {
        None => Err(StopWorkflowError::Unavailable),
        Some(stopped) => stopped.map_err(|_| StopWorkflowError::StopFailed),
    }
}

/// `ThreadManagementService.forceStopThread`: the thread's own agent is killed, its run settled and
/// its session released. The turn that ran in it tells nothing more, except where the agent's end
/// is noticed at once ([`Providers::reports_kill`]).
pub async fn force_stop(
    orchestrator: &Orchestrator,
    thread_id: &str,
    run_id: Option<&str>,
) -> Result<Value, ForceStopError> {
    let engine = &orchestrator.engine;
    let providers = &orchestrator.providers;
    // Under the thread lock no new run can start between the check and the kill. The
    // settlement below takes the lock itself, so it runs after release.
    let lock = engine.thread_lock(thread_id);
    let guard = lock.lock().await;
    let id = thread_id.to_owned();
    let records = engine
        .read(move |connection| -> rusqlite::Result<Option<Target>> {
            if read_payload(
                connection,
                "orchestration_v2_projection_threads",
                "thread_id",
                &id,
            )?
            .is_none()
            {
                return Ok(None);
            }
            let load = |table: &str| {
                payloads(
                    connection,
                    &format!("SELECT payload_json FROM {table} WHERE thread_id = ?1"),
                    &id,
                )
                .map_err(|error| rusqlite::Error::InvalidParameterName(error.0))
            };
            let runs = load("orchestration_v2_projection_runs")?;
            let provider_threads = super::thread::provider_threads(connection, &id)?;
            let target = runs
                .iter()
                .filter(|run| is_active_run(run))
                .max_by_key(|run| ordinal(run))
                .or_else(|| {
                    runs.iter()
                        .filter(|run| status(run) != "queued")
                        .max_by_key(|run| ordinal(run))
                })
                .cloned();
            let provider_turn = match &target {
                None => None,
                Some(target) => payloads(
                    connection,
                    "SELECT payload_json FROM orchestration_v2_projection_provider_turns
                         WHERE run_attempt_id = ?1 ORDER BY ordinal",
                    str_field(target, "activeAttemptId").unwrap_or_default(),
                )
                .map_err(|error| rusqlite::Error::InvalidParameterName(error.0))?
                .into_iter()
                .rfind(|turn| !is_active_run(target) || status(turn) == "running"),
            };
            Ok(Some(Target {
                provider_threads,
                target,
                provider_turn,
            }))
        })
        .await
        .map_err(|_| ForceStopError::Failed)?
        .ok_or(ForceStopError::NotFound)?;
    if run_id.is_some() && run_id != records.target.as_ref().and_then(|t| str_field(t, "id")) {
        return Err(ForceStopError::Superseded);
    }
    let mut session_ids: Vec<String> = Vec::new();
    for provider_thread in &records.provider_threads {
        if str_field(provider_thread, "appThreadId") == Some(thread_id)
            && let Some(session) = str_field(provider_thread, "providerSessionId")
            && !session_ids.iter().any(|known| known == session)
        {
            session_ids.push(session.to_owned());
        }
    }
    let mut is_shared = false;
    let mut reports_kill = false;
    for session in &session_ids {
        is_shared |= !other_working_threads(orchestrator, thread_id, session)
            .await
            .is_empty();
        reports_kill |= providers.reports_kill(session).await;
    }
    let cut = |reported: bool| {
        if let Some(run) = &records.target
            && is_active_run(run)
            && !is_shared
            && !reported
        {
            engine.cut_run(str_field(run, "id").unwrap_or_default());
        }
    };
    cut(reports_kill);
    // Shared scopes are never tracked per thread, so this only kills the thread's own agent.
    let killed = providers.kill_thread(thread_id, &session_ids).await;
    cut(killed && reports_kill);
    drop(guard);
    if let Some(run) = &records.target {
        let target_run_id = str_field(run, "id").unwrap_or_default().to_owned();
        let command_id = format!(
            "server:force-stop:{target_run_id}:{}",
            crate::time::now_ms()
        );
        let owned = |command_type: &str| OwnedCommand {
            command_id: command_id.clone(),
            command_type: command_type.to_owned(),
            thread_id: thread_id.to_owned(),
        };
        let id = thread_id.to_owned();
        match &records.provider_turn {
            None if !is_active_run(run) => {}
            None => {
                let cid = command_id.clone();
                let live: HashSet<String> =
                    providers.live_session_ids().await.into_iter().collect();
                let lock = engine.thread_lock(thread_id);
                let _guard = lock.lock().await;
                // `allowAlreadySettled`: a run that settled meanwhile is not an error.
                let _ = engine
                    .command(owned("run.interrupt"), move |connection| {
                        let Ok(mut plan) = commands::decide_interrupt(
                            connection,
                            &cid,
                            &id,
                            Some(&target_run_id),
                            Some(FORCE_STOP_REASON),
                            Some(&live),
                            false,
                        ) else {
                            return Ok(Plan::default());
                        };
                        plan.effects
                            .retain(|effect| effect.request["type"] != "delegated-tasks.stop");
                        Ok(plan)
                    })
                    .await;
            }
            Some(turn) => {
                let live: HashSet<String> =
                    providers.live_session_ids().await.into_iter().collect();
                let provider_thread_id = str_field(turn, "providerThreadId").map(str::to_owned);
                let turn_id = str_field(turn, "id").unwrap_or_default().to_owned();
                let lock = engine.thread_lock(thread_id);
                let _guard = lock.lock().await;
                engine
                    .command(owned("thread.background-work.settle"), move |connection| {
                        decide_background_work_settle(
                            connection,
                            &id,
                            provider_thread_id.as_deref(),
                            &turn_id,
                            Some(FORCE_STOP_REASON),
                            &live,
                        )
                    })
                    .await
                    .map_err(|_| ForceStopError::Failed)?;
            }
        }
    }
    let through = records.target.as_ref().map_or(0, ordinal);
    let mut shared = false;
    let mut shared_with: Vec<String> = Vec::new();
    for session in &session_ids {
        if !providers.holds_session(session).await {
            continue;
        }
        let others = other_working_threads(orchestrator, thread_id, session).await;
        for other in &others {
            if !shared_with.contains(other) {
                shared_with.push(other.clone());
            }
        }
        if !others.is_empty() {
            shared = true;
            providers.detach(thread_id, session, false).await;
            continue;
        }
        // `releaseUnlessBusy` keeps a session a newer run of this thread took over.
        if later_run_active(orchestrator, thread_id, session, through).await {
            if let Some(turn) = &records.provider_turn {
                let ids = (str_field(turn, "providerThreadId"), str_field(turn, "id"));
                let (thread, turn) = (ids.0.unwrap_or_default(), ids.1.unwrap_or_default());
                if let Err(error) = providers.interrupt(session, thread, turn).await {
                    eprintln!("force stop: the ended turn still runs: {error}");
                }
            }
            continue;
        }
        providers.release(session).await;
    }
    let outcome = if killed {
        "killed"
    } else if shared {
        "shared"
    } else {
        "released"
    };
    Ok(json!({"outcome": outcome, "sharedWithThreadIds": shared_with}))
}

/// A newer active run bound to a provider thread on this session (an unreadable thread counts).
async fn later_run_active(
    orchestrator: &Orchestrator,
    thread_id: &str,
    session: &str,
    through: i64,
) -> bool {
    let id = thread_id.to_owned();
    let session = session.to_owned();
    orchestrator
        .engine
        .read(move |connection| {
            let mut statement = connection.prepare(
                "SELECT 1 FROM orchestration_v2_projection_runs r
                 JOIN orchestration_v2_projection_provider_threads p
                   ON p.provider_thread_id = json_extract(r.payload_json, '$.providerThreadId')
                 WHERE r.thread_id = ?1 AND r.ordinal > ?2
                   AND r.status IN ('preparing', 'starting', 'running', 'waiting')
                   AND json_extract(p.payload_json, '$.providerSessionId') = ?3
                 LIMIT 1",
            )?;
            statement.exists(rusqlite::params![id, through, session])
        })
        .await
        .unwrap_or(true)
}

/// `otherWorkingThreads`: other threads with a working run or background work on a session that
/// serves several threads; empty for a one-thread session.
async fn other_working_threads(
    orchestrator: &Orchestrator,
    thread_id: &str,
    session: &str,
) -> Vec<String> {
    let id = thread_id.to_owned();
    let session = session.to_owned();
    orchestrator
        .engine
        .read(move |connection| {
            let multiple: Option<bool> = connection
                .query_row(
                    "SELECT json_extract(payload_json,
                       '$.capabilities.sessions.supportsMultipleProviderThreadsPerSession')
                     FROM orchestration_v2_projection_provider_sessions
                     WHERE provider_session_id = ?1",
                    [&session],
                    |row| row.get(0),
                )
                .ok()
                .flatten();
            if multiple != Some(true) {
                return Ok(Vec::new());
            }
            let mut statement = connection.prepare(
                "SELECT DISTINCT p.thread_id FROM orchestration_v2_projection_provider_threads p
                 WHERE json_extract(p.payload_json, '$.providerSessionId') = ?1
                   AND p.thread_id <> ?2
                   AND (EXISTS (SELECT 1 FROM orchestration_v2_projection_runs r
                          WHERE r.thread_id = p.thread_id
                            AND r.status IN ('preparing', 'starting', 'running', 'waiting'))
                     OR EXISTS (SELECT 1 FROM orchestration_v2_projection_provider_threads b
                          WHERE b.thread_id = p.thread_id
                            AND json_array_length(json_extract(b.payload_json,
                                  '$.pendingBackgroundTasks')) > 0))
                 ORDER BY p.thread_id",
            )?;
            let rows = statement.query_map(rusqlite::params![session, id], |row| row.get(0))?;
            rows.collect()
        })
        .await
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A provider turn does not name its thread, so its last event once went to no thread at all.
    #[test]
    fn a_dead_childs_open_turn_ends_on_its_thread() {
        let connection = Connection::open_in_memory().unwrap();
        let root = json!({"id": "root", "threadId": "child", "status": "running"});
        let turn =
            json!({"id": "turn", "nodeId": "root", "runAttemptId": null, "status": "running"});
        connection
            .execute_batch(&format!(
                "CREATE TABLE orchestration_v2_projection_nodes (thread_id, run_id, kind, status, payload_json);
                 CREATE TABLE orchestration_v2_projection_turn_items (thread_id, run_id, status, ordinal, payload_json);
                 CREATE TABLE orchestration_v2_projection_provider_turns (thread_id, payload_json);
                 INSERT INTO orchestration_v2_projection_nodes VALUES ('child', NULL, 'root_turn', 'running', '{root}');
                 INSERT INTO orchestration_v2_projection_provider_turns VALUES ('child', '{turn}');"
            ))
            .unwrap();
        let mut ending = SubagentEnding::new(&connection, "cancelled", "now", &[]);
        assert!(ending.runless_turns("child", None).is_ok());
        let ended: Vec<_> = (ending.events.iter())
            .map(|event| (event.kind, event.thread_id.as_str()))
            .collect();
        let expected = [
            ("node.updated", "child"),
            ("provider-turn.updated", "child"),
        ];
        assert_eq!(ended, expected);
    }
}
