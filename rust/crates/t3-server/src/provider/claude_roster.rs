//! Claude's background-task roster (`pendingBackgroundTasksByNativeThread`): the shells a turn
//! left running, published on the provider thread as `pendingBackgroundTasks`. Subagents are
//! counted by their own lifecycle, so only `local_bash` tasks are listed.

use serde_json::{Map, Value, json};

use super::claude_adapter::{ClaudeTurn, classify, turn_item_id};
use super::claude_subagents::is_non_subagent_task;
use crate::orchestration::sink::Event;
use crate::time::now_iso;

/// Task ids to the tool calls that started them, kept for 64 tasks (`toolUseIdsByTaskId`).
const TOOL_USE_IDS_KEPT: usize = 64;

#[derive(Default)]
pub struct Roster {
    tasks: Vec<Value>,
    tool_use_ids: Vec<(String, String)>,
}

impl Roster {
    pub fn published(&self) -> Value {
        json!(self.tasks)
    }

    fn tool_use_id(&self, task_id: &str) -> Option<&str> {
        self.tool_use_ids
            .iter()
            .find(|(task, _)| task == task_id)
            .map(|(_, tool)| tool.as_str())
    }

    fn remember(&mut self, task_id: &str, tool_use_id: &str) {
        self.tool_use_ids.retain(|(task, _)| task != task_id);
        self.tool_use_ids
            .push((task_id.to_owned(), tool_use_id.to_owned()));
        if self.tool_use_ids.len() > TOOL_USE_IDS_KEPT {
            self.tool_use_ids.remove(0);
        }
    }
}

/// `claudePendingBackgroundTask`.
fn pending_task(
    task_id: &str,
    monitor: bool,
    description: Option<&str>,
    parent_task_id: &Value,
    tool_use_id: Option<&str>,
) -> Map<String, Value> {
    let mut task = Map::new();
    task.insert("taskId".into(), json!(task_id));
    task.insert(
        "kind".into(),
        json!(if monitor { "monitor" } else { "command" }),
    );
    if let Some(description) = description.filter(|d| !d.trim().is_empty()) {
        task.insert("description".into(), json!(description));
    }
    if let Some(parent) = parent_task_id.as_str().filter(|p| !p.trim().is_empty()) {
        task.insert("parentTaskId".into(), json!(parent));
    }
    if let Some(tool_use_id) = tool_use_id {
        task.insert("nativeItemId".into(), json!(tool_use_id));
    }
    task
}

impl ClaudeTurn {
    /// `backgroundTaskLaunch`: the command a shell task runs and the tool call that started it.
    fn task_launch(&self, tool_use_id: Option<&str>) -> (Map<String, Value>, bool) {
        let launch = tool_use_id.and_then(|id| {
            self.tools
                .get(id)
                .or_else(|| self.subagents.tool_calls.get(id))
                .map(|tool| (id, tool))
        });
        let Some((id, tool)) = launch else {
            return (Map::new(), false);
        };
        let monitor = tool.name == "Monitor";
        let command = (classify(&tool.name).0 == "command_execution" || monitor)
            .then(|| tool.input["command"].as_str())
            .flatten()
            .filter(|command| !command.trim().is_empty());
        let mut fields = Map::new();
        if let Some(command) = command {
            fields.insert("command".into(), json!(command));
            fields.insert("itemId".into(), json!(turn_item_id(id)));
            let source = tool
                .child
                .as_ref()
                .map_or(&self.ctx.thread_id, |(thread, _)| thread);
            fields.insert("sourceThreadId".into(), json!(source));
        }
        (fields, monitor)
    }

    /// `applyBackgroundTaskRosterMessage` while a turn runs.
    pub(crate) fn on_roster_frame(&mut self, message: &Value) -> Vec<Event> {
        let task_id = message["task_id"].as_str().unwrap_or_default();
        let changed = match message["subtype"].as_str() {
            Some("background_tasks_changed") => {
                let Some(entries) = message["tasks"].as_array() else {
                    return Vec::new();
                };
                let mut next = Vec::new();
                for entry in entries {
                    let Some(id) = entry["task_id"].as_str().filter(|id| !id.is_empty()) else {
                        continue;
                    };
                    if entry["task_type"] != "local_bash" {
                        continue;
                    }
                    let tool_use_id = self
                        .subagents
                        .roster
                        .tool_use_id(id)
                        .map(str::to_owned)
                        .or_else(|| {
                            self.subagents
                                .roster
                                .tasks
                                .iter()
                                .find(|task| task["taskId"] == id)
                                .and_then(|task| task["nativeItemId"].as_str().map(str::to_owned))
                        });
                    let was_monitor = self
                        .subagents
                        .roster
                        .tasks
                        .iter()
                        .any(|task| task["taskId"] == id && task["kind"] == "monitor");
                    let (mut fields, monitor) = self.task_launch(tool_use_id.as_deref());
                    fields.extend(pending_task(
                        id,
                        monitor || was_monitor,
                        entry["description"].as_str(),
                        &entry["parent_task_id"],
                        tool_use_id.as_deref(),
                    ));
                    next.push(Value::Object(fields));
                }
                self.subagents.roster.tasks = next;
                true
            }
            Some("task_started") if is_non_subagent_task(message) => {
                let tool_use_id = message["tool_use_id"]
                    .as_str()
                    .map(str::trim)
                    .filter(|id| !id.is_empty());
                if let Some(tool_use_id) = tool_use_id {
                    self.subagents.roster.remember(task_id, tool_use_id);
                }
                if message["is_backgrounded"] == false {
                    return Vec::new();
                }
                let (mut fields, monitor) = self.task_launch(message["tool_use_id"].as_str());
                fields.extend(pending_task(
                    task_id,
                    monitor,
                    message["description"].as_str(),
                    &message["parent_task_id"],
                    tool_use_id,
                ));
                let task = Value::Object(fields);
                let tasks = &mut self.subagents.roster.tasks;
                match tasks
                    .iter_mut()
                    .find(|existing| existing["taskId"] == task_id)
                {
                    Some(existing) => *existing = task,
                    None => tasks.push(task),
                }
                true
            }
            Some("task_notification") => {
                let roster = &mut self.subagents.roster;
                roster.tool_use_ids.retain(|(task, _)| task != task_id);
                let before = roster.tasks.len();
                roster.tasks.retain(|task| task["taskId"] != task_id);
                roster.tasks.len() != before
            }
            _ => false,
        };
        if !changed {
            return Vec::new();
        }
        let mut thread = self.provider_thread.clone();
        // With no turn running the thread is idle (`emitRosterUpdate`).
        if self.settled {
            thread["status"] = json!("idle");
        } else if thread["status"] == "idle" {
            thread["status"] = json!("active");
        }
        thread["providerSessionId"] = json!(self.ctx.provider_session_id);
        thread["pendingBackgroundTasks"] = self.subagents.roster.published();
        thread["updatedAt"] = json!(now_iso());
        let thread = crate::orchestration::commands::canonical_provider_thread(thread);
        self.provider_thread = thread.clone();
        let root = self.ctx.root_node_id.clone();
        vec![self.event("provider-thread.updated", Some(&root), thread)]
    }
}
