//! Subagents a Pi `subagent` call runs: rows from the call's own results, and the members of runs
//! that go on after the call, which the pi-subagents extension reports in a widget.

use std::collections::HashMap;
use std::time::Duration;

use serde_json::{Value, json};
use tokio::time::Instant;

use super::pi_adapter::{DRIVER, PiTurn, content_text, native_ref};
use crate::orchestration::sink::Event;
use crate::orchestration::{ids, str_field};
use crate::time::now_iso;

const PROGRESS_CHARS: usize = 200;
const RESULT_CHARS: usize = 10_000;
const ASYNC_PREFIX: &str = "PI_SUBAGENT_ASYNC_JSON:";
/// How long a finished run holds an idle session for the wake that brings its result.
const COMPLETION_WAKE_GRACE: Duration = Duration::from_secs(5);

/// A subagent a call showed as running.
struct Task {
    agent: String,
    prompt: String,
    model: Value,
}

/// The running subagents of each call, by task key.
#[derive(Default)]
pub(super) struct OpenTasks(HashMap<String, Vec<(String, Task)>>);

struct Shown<'a> {
    status: &'a str,
    progress: Option<String>,
    result: Option<String>,
}

/// JavaScript's `slice` over the text.
fn clip(text: &str, units: usize) -> String {
    match text.encode_utf16().count() {
        length if length <= units => text.to_owned(),
        _ => String::from_utf16_lossy(&text.encode_utf16().take(units).collect::<Vec<_>>()),
    }
}

/// `piSubagentOutput`.
fn output(result: &Value) -> String {
    let stopped = str_field(result, "stopReason");
    if result["exitCode"].as_f64().unwrap_or(0.0) != 0.0
        || matches!(stopped, Some("error" | "aborted"))
    {
        let reported = ["errorMessage", "stderr"]
            .into_iter()
            .filter_map(|key| str_field(result, key))
            .find(|text| !text.is_empty());
        if let Some(reported) = reported {
            return reported.to_owned();
        }
    }
    result["messages"]
        .as_array()
        .into_iter()
        .flatten()
        .rev()
        .filter(|message| message["role"] == "assistant")
        .map(|message| content_text(&message["content"]))
        .find(|text| !text.is_empty())
        .unwrap_or_default()
}

impl PiTurn {
    /// `emitSubagentTasks`; an ended call also closes what it still showed as running. Returns
    /// the async run the call launched, when it has no results of its own.
    pub(super) fn on_subagent_call(
        &mut self,
        record: &Value,
        ended: bool,
    ) -> (Vec<Event>, Option<String>) {
        let Some(call) = str_field(record, "toolCallId") else {
            return (Vec::new(), None);
        };
        let result = &record[if ended { "result" } else { "partialResult" }];
        let details = &result["details"];
        let mut events = Vec::new();
        let mut launched = None;
        if let Some(results) = details["results"].as_array() {
            for (index, result) in results.iter().enumerate() {
                let (Some(agent), Some(task)) =
                    (str_field(result, "agent"), str_field(result, "task"))
                else {
                    continue;
                };
                let finished = ended || result["finished"] == true;
                let stopped = str_field(result, "stopReason");
                let status = match stopped {
                    _ if !finished => "running",
                    Some("aborted") => "interrupted",
                    Some("error") => "failed",
                    _ if result["exitCode"].as_f64().unwrap_or(0.0) != 0.0 => "failed",
                    _ => "completed",
                };
                let key = result["step"]
                    .as_f64()
                    .map_or_else(|| index.to_string(), |step| step.to_string());
                let task = Task {
                    agent: agent.to_owned(),
                    prompt: task.to_owned(),
                    model: json!(str_field(result, "model")),
                };
                let text = Some(output(result)).filter(|text| !text.is_empty());
                let shown = Shown {
                    status,
                    progress: text
                        .as_ref()
                        .filter(|_| !finished)
                        .map(|text| clip(text, PROGRESS_CHARS)),
                    result: text
                        .filter(|_| finished)
                        .map(|text| clip(&text, RESULT_CHARS)),
                };
                events.extend(self.subagent_row(call, &key, &task, shown));
                let open = self.open_tasks.0.entry(call.to_owned()).or_default();
                let known = open.iter().position(|(known, _)| *known == key);
                match known {
                    Some(at) if finished => drop(open.remove(at)),
                    Some(at) => open[at].1 = task,
                    None if finished => {}
                    None => open.push((key, task)),
                }
            }
            if events.is_empty() {
                launched = str_field(details, "asyncId").map(str::to_owned);
            }
        }
        if ended {
            // A call that throws answers with its message alone.
            let error = (record["isError"] == true).then(|| content_text(&result["content"]));
            let status = self.ended_tool_status(record);
            for (key, task) in self.open_tasks.0.remove(call).unwrap_or_default() {
                let shown = Shown {
                    status,
                    progress: None,
                    result: error
                        .as_deref()
                        .filter(|text| !text.is_empty())
                        .map(|text| clip(text, RESULT_CHARS)),
                };
                events.extend(self.subagent_row(call, &key, &task, shown));
            }
        }
        (events, launched)
    }

    /// `emitSubagent`.
    fn subagent_row(&mut self, call: &str, key: &str, task: &Task, shown: Shown) -> Vec<Event> {
        let native_id = format!("{call}:subagent:{key}");
        let node_id = ids::provider_node(DRIVER, &native_id);
        let now = now_iso();
        let started = self.item_started(&native_id, &now);
        let open = matches!(shown.status, "running" | "pending" | "waiting");
        let completed = (!open).then_some(now.as_str());
        let mut subagent = json!({
            "id": node_id,
            "threadId": self.ctx.thread_id,
            "runId": self.ctx.run_id,
            "parentNodeId": ids::provider_node(DRIVER, call),
            "origin": "provider_native",
            "createdBy": "agent",
            "driver": DRIVER,
            "providerInstanceId": self.ctx.instance_id,
            "providerThreadId": self.ctx.provider_thread_id,
            "childThreadId": null,
            "nativeTaskRef": native_ref(&native_id, "strong"),
            "prompt": task.prompt,
            "title": task.agent,
            "model": task.model,
            "status": shown.status,
            "result": shown.result,
            "startedAt": started,
            "completedAt": completed,
            "updatedAt": now,
        });
        let mut item = self.base_item(&native_id, &started, &now);
        for (field, value) in [
            ("status", json!(shown.status)),
            ("title", json!(task.agent)),
            ("completedAt", json!(completed)),
            ("type", json!("subagent")),
            ("subagentId", json!(node_id)),
            ("origin", json!("provider_native")),
            ("driver", json!(DRIVER)),
            ("providerInstanceId", json!(self.ctx.instance_id)),
            ("childThreadId", Value::Null),
            ("prompt", json!(task.prompt)),
            ("result", json!(shown.result)),
        ] {
            item[field] = value;
        }
        if let Some(progress) = shown.progress {
            subagent["progress"] = json!(progress);
            item["progress"] = json!(progress);
        }
        vec![
            self.event("subagent.updated", Some(&node_id), subagent),
            self.item_event(item),
        ]
    }
}

/// `piAsyncSubagentStatus`.
fn async_status(state: &Value) -> Option<&'static str> {
    Some(match state.as_str()? {
        "queued" => "pending",
        "running" => "running",
        "paused" => "waiting",
        "complete" | "partial" => "completed",
        "failed" | "rejected" => "failed",
        "stopped" => "interrupted",
        _ => return None,
    })
}

struct AsyncRun {
    id: String,
    turn_id: String,
    call: String,
    /// What each member was last shown as.
    shown: HashMap<String, String>,
}

/// Runs that go on after the call that launched them.
#[derive(Default)]
pub(super) struct AsyncRuns {
    runs: Vec<AsyncRun>,
    /// The launch snapshot comes before the call's result names its run.
    latest: Vec<Value>,
    /// Turns whose finished runs wait for Pi's wake, and until when.
    holds: Vec<(String, Instant)>,
}

impl AsyncRuns {
    pub fn is_idle(&self) -> bool {
        self.runs.is_empty() && self.holds.is_empty()
    }

    pub fn owns(&self, turn_id: &str) -> bool {
        self.runs.iter().any(|run| run.turn_id == turn_id)
    }

    pub fn next_release(&self) -> Option<Instant> {
        self.holds.iter().map(|(_, at)| *at).min()
    }

    pub fn release_due(&mut self) {
        let now = Instant::now();
        self.holds.retain(|(_, at)| *at > now);
    }

    /// A wake or a new turn takes the finished runs' place.
    pub fn release_all(&mut self) {
        self.holds.clear();
    }

    /// Follows the run a call launched; `false` when it is known.
    pub fn launch(&mut self, id: String, turn_id: &str, call: &str) -> bool {
        if self.runs.iter().any(|run| run.id == id) {
            return false;
        }
        self.runs.push(AsyncRun {
            id,
            turn_id: turn_id.to_owned(),
            call: call.to_owned(),
            shown: HashMap::new(),
        });
        true
    }

    /// `updateAsyncSubagents`: the snapshots of a widget, one after the other.
    pub fn snapshots(record: &Value) -> Vec<Vec<Value>> {
        record["widgetLines"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|line| line.as_str()?.strip_prefix(ASYNC_PREFIX))
            .filter_map(|text| serde_json::from_str::<Value>(text).ok())
            .filter_map(|snapshot| Some(snapshot["runs"].as_array()?.clone()))
            .collect()
    }

    pub fn remember(&mut self, runs: Vec<Value>) {
        self.latest = runs;
    }

    /// The turns that launched the runs of the last snapshot, in its order.
    pub fn reported(&self) -> Vec<(String, String)> {
        self.latest
            .iter()
            .filter_map(|run| str_field(run, "id"))
            .filter_map(|id| self.runs.iter().find(|run| run.id == id))
            .map(|run| (run.id.clone(), run.turn_id.clone()))
            .collect()
    }

    /// `updateAsyncRun`: the members whose state changed. A run ends once its members did.
    pub fn update(&mut self, id: &str, turn: &mut PiTurn, session_idle: bool) -> Vec<Event> {
        let Some(at) = self.runs.iter().position(|run| run.id == id) else {
            return Vec::new();
        };
        let Some(snapshot) = self.latest.iter().find(|run| run["id"] == id) else {
            return Vec::new();
        };
        let run = &mut self.runs[at];
        let mut events = Vec::new();
        let mut members_ended = true;
        for child in snapshot["children"].as_array().into_iter().flatten() {
            let (Some(key), Some(agent), Some(status)) = (
                str_field(child, "id").filter(|_| child["kind"] == "step"),
                str_field(child, "agent"),
                async_status(&child["state"]),
            ) else {
                continue;
            };
            members_ended &= !matches!(status, "running" | "pending");
            let model = json!(str_field(child, "model"));
            let state = format!("{status}:{model}");
            if run.shown.get(key) == Some(&state) {
                continue;
            }
            run.shown.insert(key.to_owned(), state);
            let task = Task {
                agent: agent.to_owned(),
                prompt: String::new(),
                model,
            };
            let shown = Shown {
                status,
                progress: None,
                result: None,
            };
            events.extend(turn.subagent_row(&run.call, key, &task, shown));
        }
        let ended = async_status(&snapshot["state"])
            .is_some_and(|status| !matches!(status, "running" | "pending"));
        if ended && members_ended {
            let run = self.runs.remove(at);
            // A busy session hears the result as a steer, an idle one through a later wake.
            if session_idle && !self.owns(&run.turn_id) {
                self.holds
                    .push((run.turn_id, Instant::now() + COMPLETION_WAKE_GRACE));
            }
        }
        events
    }
}
