//! Claude Code subagents (`ClaudeAdapterV2.ts`: `rememberClaudeSubagentLaunch`,
//! `updateClaudeSubagentNode`, `emitSubagentConversationMessage`, `emitSubagentThinking`,
//! `startSubagentToolCall`, the `task_started` / `task_progress` / `task_notification` handling
//! and the frames Claude streams for a subagent with its `parent_tool_use_id`).
//!
//! Each task Claude starts for an `Agent` call becomes a `subagent` node and row on the launching
//! turn plus a child app thread; the subagent's own tool calls, thinking and replies show on that
//! child thread without a run of their own. The registry is the session's
//! (`sessionSubagentsByTaskId`): it outlives the turn that launched a subagent.

use std::collections::{HashMap, HashSet, VecDeque};

use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use super::claude_adapter::{ClaudeTurn, DRIVER, Tool};
use super::claude_catalog::Scope;
use super::claude_wake::Retired;
use crate::orchestration::sink::Event;
use crate::orchestration::{ids, str_field};
use crate::time::now_iso;

/// `PENDING_CLAUDE_SUBAGENT_CAP` / `PENDING_CLAUDE_SUBAGENT_FRAME_CAP`.
const PENDING_CAP: usize = 64;
const PENDING_FRAME_CAP: usize = 256;

/// `PendingClaudeSubagentLaunch`: what the `Agent` call asked for, until its task starts.
#[derive(Clone, Default)]
struct PendingLaunch {
    model: Option<String>,
    effort: Option<String>,
    owner_tool_use_id: Option<String>,
}

/// `CLAUDE_WORKFLOW_TASK_TYPE`.
pub(crate) const WORKFLOW_TASK_TYPE: &str = "local_workflow";

/// A subagent's child thread and its root node.
#[derive(Clone)]
pub(crate) struct ChildThread {
    pub thread: String,
    pub root: String,
}

/// `ActiveClaudeSubagent`.
#[derive(Clone)]
pub struct Subagent {
    pub task: Value,
    native_task_type: Option<String>,
    root_node_id: String,
    pub(crate) child: ChildThread,
    turn_item_id: String,
    provider_turn_id: String,
    run_tool_use_id: Option<String>,
    /// Its child thread, once offered to the store.
    pub(crate) child_thread: Option<Value>,
    effort: Option<String>,
    result_native_item_id: String,
    last_assistant_text: Option<String>,
    last_assistant_message_id: Option<String>,
}

impl Subagent {
    fn task_id(&self) -> String {
        self.task["nativeTaskRef"]["nativeId"]
            .as_str()
            .or_else(|| self.task["id"].as_str())
            .unwrap_or_default()
            .to_owned()
    }

    pub(crate) fn running(&self) -> bool {
        self.task["status"] == "running"
    }

    /// Its transcript can still tell its effort.
    fn reads_effort(&self) -> bool {
        self.effort.is_none()
            && self.task.get("modelSelection").is_some()
            && self.native_task_type.as_deref() != Some(WORKFLOW_TASK_TYPE)
    }
}

/// The session's subagents, their launches and the frames that arrived before their task.
#[derive(Default)]
pub struct Registry {
    by_task: HashMap<String, Subagent>,
    task_by_tool_use: HashMap<String, String>,
    pending_launches: Vec<(String, PendingLaunch)>,
    pending_frames: Vec<(String, Vec<Value>)>,
    /// `subagentToolCalls`: tool calls running on child threads.
    pub(crate) tool_calls: HashMap<String, Tool>,
    /// `nestedSubagentTaskIds`.
    nested: HashSet<String>,
    /// What background work owes the idle root.
    pub(crate) wake: super::claude_wake::Wake,
    /// The shells left running in the background.
    pub(crate) roster: super::claude_roster::Roster,
    /// Ended runs whose last subagent settled: nothing more is recorded for them.
    pub(crate) closed_runs: HashSet<String>,
    pub(crate) transcripts: Option<super::claude_transcripts::Transcripts>,
    pub(crate) running: super::claude_transcripts::Running,
    pub(crate) watched: super::claude_workflows::Watched,
    /// Task notifications already applied to a finished turn while idle, by frame uuid.
    pub(crate) applied: HashSet<String>,
}

/// One `updateClaudeSubagentNode` call.
#[derive(Default)]
pub struct Update {
    pub task_id: String,
    pub tool_use_id: Option<String>,
    pub prompt: Option<String>,
    pub title: Option<String>,
    pub model: Option<String>,
    pub effort: Option<String>,
    pub owner: Option<String>,
    pub native_task_type: Option<String>,
    pub progress: Option<String>,
    pub result: Option<String>,
    pub status: &'static str,
    pub reopen: bool,
    pub native_run_id: Option<String>,
    /// The frame a workflow's progress is read from, its name and its files.
    pub workflow_frame: Option<Value>,
    pub workflow_name: Option<String>,
    pub run_handles: Option<Value>,
}

/// `idAllocator.derive.subagentThread`: the hashed legacy id of the native child thread.
pub fn subagent_thread_id(native_thread_id: &str) -> String {
    let legacy = format!(
        "thread:provider:{DRIVER}:native-thread:{}",
        ids::enc(native_thread_id)
    );
    let digest = Sha256::digest(legacy.as_bytes());
    let hex: String = digest.iter().map(|byte| format!("{byte:02x}")).collect();
    format!("thread:subagent:{}", &hex[..16])
}

pub(crate) fn native_ref(native_id: &str) -> Value {
    json!({"driver": DRIVER, "nativeId": native_id, "strength": "strong"})
}

/// `resolveClaudeModelSlug`: a catalog slug, or the model an alias names.
fn canonical_model(scope: &Scope, model: &str) -> String {
    scope.model_slug(model).unwrap_or_else(|| model.to_owned())
}

/// `claudeSubagentModelSelection`: effort only when the model offers that level.
fn model_selection(scope: &Scope, instance_id: &str, model: &str, effort: Option<&str>) -> Value {
    let mut selection = json!({"instanceId": instance_id, "model": model});
    if let Some(effort) = effort
        && scope.offers_option(model, "effort", effort)
    {
        selection["options"] = json!([{"id": "effort", "value": effort}]);
    }
    selection
}

fn str_input(input: &Value, key: &str) -> Option<String> {
    input[key]
        .as_str()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
}

/// `isClaudeNonSubagentTask`: `local_bash` tasks are background commands, not subagents.
pub fn is_non_subagent_task(message: &Value) -> bool {
    message["task_type"] == "local_bash"
}

const TOOLS_USED_NOTE: &str = "<tools-used-before-summary>";

/// `claudeSubagentRawResultText`.
fn raw_result_text(output: Option<&Value>) -> String {
    let Some(value) = output else {
        return String::new();
    };
    let content = if value.is_array() {
        Some(value)
    } else {
        value.get("content")
    };
    if let Some(parts) = content.and_then(Value::as_array) {
        let text = parts
            .iter()
            .filter(|part| part["type"] == "text")
            .filter_map(|part| part["text"].as_str())
            .collect::<Vec<_>>()
            .join("\n");
        if !text.is_empty() {
            return text;
        }
    }
    match value {
        Value::String(text) => text.clone(),
        other => super::claude_adapter::json_for_tool(other),
    }
}

fn strip_tools_used_note(text: &str) -> &str {
    let trimmed = text.trim_start();
    if let Some(rest) = trimmed.strip_prefix(TOOLS_USED_NOTE)
        && let Some(end) = rest.find("</tools-used-before-summary>")
        && !rest[..end].contains('<')
    {
        return rest[end + "</tools-used-before-summary>".len()..].trim_start();
    }
    text
}

/// `claudeSubagentResultText`: the report without Claude's framing and trailers.
pub fn result_text(output: Option<&Value>) -> String {
    let raw = raw_result_text(output);
    let mut text = strip_tools_used_note(&raw).to_owned();
    // `CLAUDE_USAGE_TRAILER`.
    if let Some(start) = text.rfind("<usage>") {
        let tail = &text[start..];
        if let Some(end) = tail.find("</usage>")
            && !tail[7..end].contains('<')
            && tail[end + 8..].trim().is_empty()
            && (start == 0 || text[..start].ends_with('\n'))
        {
            text.truncate(start.saturating_sub(usize::from(start > 0)));
        }
    }
    // `CLAUDE_AGENT_ID_TRAILER`.
    if let Some(start) = text.rfind("agentId: ") {
        let line = text[start..].trim_end();
        let rest = &line["agentId: ".len()..];
        let id_len = rest
            .find(|c: char| !(c.is_alphanumeric() || c == '_' || c == '-'))
            .unwrap_or(rest.len());
        let id = &rest[..id_len];
        let expected = format!(" (use SendMessage with to: '{id}'");
        if id_len > 0
            && rest[id_len..].starts_with(&expected)
            && line.ends_with(')')
            && !line.contains('\n')
            && (start == 0 || text[..start].ends_with('\n'))
        {
            text.truncate(start.saturating_sub(usize::from(start > 0)));
        }
    }
    // `CLAUDE_HAND_BACK_FRAME`.
    const FRAME: &str = "[Subagent hand-back] The text below is the final report of a subagent ";
    if let Some(rest) = text.strip_prefix(FRAME)
        && let Some(newline) = rest.find('\n')
        && rest[..newline].ends_with(" The report follows:")
    {
        return rest[newline + 1..]
            .split('\n')
            .map(|line| line.strip_prefix("  ").unwrap_or(line))
            .collect::<Vec<_>>()
            .join("\n");
    }
    text
}

/// `isClaudeSubagentAsyncLaunchAck`.
fn is_async_launch_ack(output: Option<&Value>) -> bool {
    if let Some(value) = output
        && (value["isAsync"] == true || value["status"] == "async_launched")
    {
        return true;
    }
    strip_tools_used_note(&raw_result_text(output))
        .starts_with("Async agent launched successfully.")
}

/// `claudeToolResultSettlesSubagent`: a background launch only acknowledges the start.
pub fn result_settles(is_error: bool, output: Option<&Value>) -> bool {
    is_error
        || (super::claude_workflows::run_handles(output).is_none() && !is_async_launch_ack(output))
}

/// `claudeSettledSubagentToolUseIds`: the calls a root tool result ends.
pub fn settled_tool_uses(frame: &Value) -> Vec<String> {
    if frame["type"] != "user" || !frame["parent_tool_use_id"].is_null() {
        return Vec::new();
    }
    super::claude_tools::result_entries(frame)
        .into_iter()
        .filter(|(result, output)| {
            result_settles(
                super::claude_tools::is_result_error(result),
                output.value().as_ref(),
            )
        })
        .filter_map(|(result, _)| result["tool_use_id"].as_str().map(str::to_owned))
        .collect()
}

impl Registry {
    /// The wake a closed CLI left is still shown by the run it was offered to.
    pub fn inherit_wake(&mut self, previous: &mut Self, held: usize) {
        self.wake = std::mem::take(&mut previous.wake);
        self.wake.inherited(held);
        self.roster.inherit_replayed(&mut previous.roster);
    }

    fn remember_launch(&mut self, tool_use_id: &str, launch: PendingLaunch) {
        if let Some((_, existing)) = self
            .pending_launches
            .iter_mut()
            .find(|(id, _)| id == tool_use_id)
        {
            if launch.model.is_some() {
                existing.model = launch.model;
            }
            if launch.effort.is_some() {
                existing.effort = launch.effort;
            }
            if launch.owner_tool_use_id.is_some() {
                existing.owner_tool_use_id = launch.owner_tool_use_id;
            }
            return;
        }
        self.pending_launches.push((tool_use_id.to_owned(), launch));
        if self.pending_launches.len() > PENDING_CAP {
            self.pending_launches.remove(0);
        }
    }

    fn pending_model(&self, tool_use_id: &str) -> Option<&str> {
        self.pending_launches
            .iter()
            .find(|(id, _)| id == tool_use_id)
            .and_then(|(_, launch)| launch.model.as_deref())
    }

    fn take_launch(&mut self, tool_use_id: &str) -> Option<PendingLaunch> {
        let index = self
            .pending_launches
            .iter()
            .position(|(id, _)| id == tool_use_id)?;
        Some(self.pending_launches.remove(index).1)
    }

    pub(crate) fn task(&self, task_id: &str) -> Option<&Subagent> {
        self.by_task.get(task_id)
    }

    pub(crate) fn set_task(&mut self, task_id: &str, task: Value) {
        if let Some(subagent) = self.by_task.get_mut(task_id) {
            subagent.task = task;
        }
    }

    /// Keeps a subagent's last reply, whose blocks arrive as separate messages of one id.
    pub(crate) fn note_reply(&mut self, task_id: &str, message_id: Option<&str>, text: &str) {
        let Some(subagent) = self.by_task.get_mut(task_id) else {
            return;
        };
        subagent.last_assistant_text = Some(
            if message_id.is_some() && message_id == subagent.last_assistant_message_id.as_deref() {
                format!(
                    "{}\n{text}",
                    subagent.last_assistant_text.as_deref().unwrap_or_default()
                )
            } else {
                text.to_owned()
            },
        );
        subagent.last_assistant_message_id = message_id.map(str::to_owned);
    }

    /// `resolveSubagentByToolUseId` at session scope.
    fn by_tool_use(&self, tool_use_id: &str) -> Option<&Subagent> {
        self.task_by_tool_use
            .get(tool_use_id)
            .and_then(|task| self.by_task.get(task))
    }

    /// Buffers a frame of a subagent whose task has not started; false when its buffer is full.
    fn buffer_frame(&mut self, tool_use_id: &str, frame: &Value) {
        if let Some((_, frames)) = self
            .pending_frames
            .iter_mut()
            .find(|(id, _)| id == tool_use_id)
        {
            if frames.len() < PENDING_FRAME_CAP {
                frames.push(frame.clone());
            }
            return;
        }
        self.pending_frames
            .push((tool_use_id.to_owned(), vec![frame.clone()]));
        if self.pending_frames.len() > PENDING_CAP {
            self.pending_frames.remove(0);
        }
    }

    /// `takeReleasableSubagentFrames`.
    pub fn take_releasable(&mut self, message: &Value) -> Vec<Value> {
        let subtype = message["subtype"].as_str().unwrap_or_default();
        if message["type"] != "system"
            || !matches!(
                subtype,
                "task_started" | "task_progress" | "task_notification"
            )
        {
            return Vec::new();
        }
        let (Some(tool_use_id), Some(task_id)) =
            (message["tool_use_id"].as_str(), message["task_id"].as_str())
        else {
            return Vec::new();
        };
        if !self.by_task.contains_key(task_id) {
            return Vec::new();
        }
        self.task_by_tool_use
            .insert(tool_use_id.to_owned(), task_id.to_owned());
        match self
            .pending_frames
            .iter()
            .position(|(id, _)| id == tool_use_id)
        {
            Some(index) => self.pending_frames.remove(index).1,
            None => Vec::new(),
        }
    }

    /// A frame read while no turn runs (the idle path of `handleSdkMessage`): whether it is held
    /// for the wake, and whether it shows the wake began so a continuation is asked for.
    pub fn on_idle_frame(&mut self, message: &Value, stash: &mut VecDeque<Value>) -> (bool, bool) {
        self.note_nested(message);
        let held: &[Value] = stash.make_contiguous();
        let system = |subtype: &str| message["type"] == "system" && message["subtype"] == subtype;
        let task = message["task_id"].as_str().unwrap_or_default();
        let notification = system("task_notification");
        let started_held = held.iter().any(|frame| {
            frame["type"] == "system"
                && frame["subtype"] == "task_started"
                && frame["task_id"] == task
        });
        // Claude delivers a subagent-owned task's notice to that subagent, so no root turn replays it.
        let pending_task =
            notification && message["owned_by_subagent"] != true && self.roster.wake_eligible(task);
        let nested_notification = notification && !pending_task && self.nested.contains(task);
        let pending_subagent = notification
            && !pending_task
            && !nested_notification
            && (self.by_task.get(task).is_some_and(Subagent::running) || started_held);
        let task_started = system("task_started");
        let known_started = task_started && self.by_task.contains_key(task);
        let resumed = known_started && !self.by_task.get(task).is_some_and(Subagent::running);
        let turn_start = system("init");
        let evidence = pending_task
            || pending_subagent
            || nested_notification
            || known_started
            || (task_started && !is_non_subagent_task(message))
            || turn_start
            || matches!(
                message["type"].as_str(),
                Some("assistant" | "user" | "result" | "rate_limit_event")
            );
        if !evidence {
            return (false, false);
        }
        match self.wake.retired() {
            Some(Retired::Unopened) if pending_task || pending_subagent => self.wake.release(),
            Some(_) if super::claude_echo::is_empty_notification_success(message) => {
                self.wake.set_retired(Retired::Unopened);
                return (false, false);
            }
            Some(_) if message["type"] == "result" => {
                self.wake.release();
                return (false, self.wake.is_held_in(held));
            }
            Some(_) if super::claude_echo::is_root_turn_frame(message) => {
                self.wake.set_retired(Retired::Opened);
                let settled = settled_tool_uses(message).into_iter().collect();
                self.wake.drop_settled(stash, &settled);
                return (false, false);
            }
            Some(_) if message["type"] == "rate_limit_event" => return (false, false),
            _ => {}
        }
        self.wake
            .hold(message, held.len(), self.roster.runs_monitor());
        if pending_task {
            let report = self.roster.wake_report(message);
            self.wake.record(task, report);
            self.roster.consume_wake_eligibility(task);
        } else if pending_subagent {
            let registered = self.by_task.get(task);
            let label = registered
                .and_then(|subagent| subagent.task["title"].as_str())
                .or_else(|| {
                    held.iter()
                        .find(|frame| {
                            frame["subtype"] == "task_started" && frame["task_id"] == task
                        })
                        .and_then(|frame| frame["description"].as_str())
                })
                .map(str::to_owned);
            let report = super::notification::Report {
                kind: "subagent",
                label,
                outcome: super::claude_wake::task_outcome(message["status"].as_str()),
                child_thread_id: registered.map(|subagent| subagent.child.thread.clone()),
                exit_code: None,
            };
            self.wake.record(task, report);
        }
        let held_notification = notification
            || held
                .iter()
                .any(|frame| frame["type"] == "system" && frame["subtype"] == "task_notification");
        let native_wake_frame = held_notification
            && matches!(message["type"].as_str(), Some("assistant" | "user"))
            && message["parent_tool_use_id"].is_null();
        let offers = pending_subagent
            || resumed
            || native_wake_frame
            || turn_start
            || message["type"] == "result";
        (true, offers)
    }

    /// A frame read while idle that a running subagent sends, which its finished turn takes
    /// instead of the wake (`settledTurnForSubagentFrame`).
    pub fn owned_by_running_subagent(&self, message: &Value, held: &[Value]) -> bool {
        let parent = message["parent_tool_use_id"].as_str();
        let task = if message["type"] == "system" && message["subtype"] == "task_progress" {
            message["task_id"].as_str().map(str::to_owned)
        } else if matches!(message["type"].as_str(), Some("assistant" | "user")) {
            parent.and_then(|parent| self.task_by_tool_use.get(parent).cloned())
        } else {
            return false;
        };
        let Some(task) = task else {
            return false;
        };
        let returned: Vec<&str> = message["message"]["content"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|block| block["type"] == "tool_result")
            .filter_map(|block| block["tool_use_id"].as_str())
            .collect();
        let held_starts = held.iter().filter(|frame| {
            frame["type"] == "system"
                && frame["subtype"] == "task_started"
                && !is_non_subagent_task(frame)
        });
        let mut started_held = false;
        for start in held_starts {
            let tool_use = start["tool_use_id"].as_str();
            started_held |= start["task_id"] == task.as_str()
                || tool_use.is_some_and(|id| Some(id) == parent || returned.contains(&id))
                || (tool_use.is_none() && !returned.is_empty());
        }
        !started_held && self.by_task.get(&task).is_some_and(Subagent::running)
    }

    /// A task notification its finished turn takes while idle: for a running, non-nested subagent.
    /// A workflow's settles in the wake it starts.
    pub fn running_notification(&self, message: &Value) -> bool {
        message["type"] == "system"
            && message["subtype"] == "task_notification"
            && message["task_id"].as_str().is_some_and(|task| {
                !self.nested.contains(task)
                    && self.by_task.get(task).is_some_and(|subagent| {
                        subagent.running() && !subagent.task["workflow"].is_object()
                    })
            })
    }

    /// A notification completes a subagent whose transcript has no reply yet: its flush is waited
    /// out once.
    pub(crate) fn awaits_flush(&self, message: &Value) -> bool {
        message["type"] == "system"
            && message["subtype"] == "task_notification"
            && message["status"] == "completed"
            && message["task_id"].as_str().is_some_and(|task| {
                self.by_task
                    .get(task)
                    .is_some_and(|subagent| subagent.running() && subagent.reads_effort())
                    && self
                        .transcripts
                        .as_ref()
                        .is_some_and(|transcripts| transcripts.unflushed(task))
            })
    }

    pub fn has_running(&self) -> bool {
        self.by_task.values().any(Subagent::running)
    }

    /// Work Claude's own goal check waits for (`liveProcessRunsBackgroundWork` `forGoalCheck`).
    pub fn defers_goal(&self) -> bool {
        self.roster.runs_tasks()
            || self.by_task.values().any(|subagent| {
                subagent.running()
                    && subagent.native_task_type.as_deref().is_none_or(|kind| {
                        super::claude_goals::GOAL_DEFERRING_TASK_TYPES.contains(&kind)
                    })
            })
    }

    /// The run a frame's subagent belongs to: a task frame's task (a start moves it to the
    /// current run), else the subagent that streams the frame (`by_parent`).
    pub fn owner_run(&self, message: &Value, by_parent: Option<String>) -> Option<String> {
        if message["type"] == "system"
            && matches!(
                message["subtype"].as_str(),
                Some("task_progress" | "task_notification")
            )
            || super::claude_transcripts::is_added(message)
        {
            let task = message["task_id"].as_str()?;
            return self.by_task.get(task)?.task["runId"]
                .as_str()
                .map(str::to_owned);
        }
        by_parent
    }

    pub fn note_nested(&mut self, message: &Value) {
        if message["type"] == "system"
            && message["subtype"] == "task_started"
            && !is_non_subagent_task(message)
            && message["spawn_depth"].as_i64().unwrap_or(1) > 1
            && let Some(task) = message["task_id"].as_str()
        {
            self.nested.insert(task.to_owned());
        }
    }
}

impl ClaudeTurn {
    pub(crate) fn child_event(
        &self,
        thread: &str,
        kind: &'static str,
        node: &str,
        payload: Value,
    ) -> Event {
        Event::new(thread, kind, &now_iso(), payload)
            .run(Some(self.event_run.as_deref().unwrap_or(&self.ctx.run_id)))
            .node(Some(node))
            .driver(Some(DRIVER))
            .instance(Some(&self.ctx.instance_id))
    }

    /// The subagent a tool use launched, by this turn's or the session's record.
    pub(crate) fn subagent_by_tool_use(&self, tool_use_id: &str) -> Option<&Subagent> {
        self.subagents.by_tool_use(tool_use_id).or_else(|| {
            self.turn_subagent_tool_uses
                .get(tool_use_id)
                .and_then(|task| self.subagents.by_task.get(task))
        })
    }

    pub(crate) fn has_subagents(&self) -> bool {
        !self.turn_subagent_tasks.is_empty() || !self.turn_subagent_tool_uses.is_empty()
    }

    /// `rememberClaudeSubagentLaunch` for an `Agent` call.
    pub(crate) fn remember_launch(
        &mut self,
        tool_use_id: &str,
        input: &Value,
        owner: Option<&str>,
    ) {
        if self.turn_subagent_tool_uses.contains_key(tool_use_id) {
            return;
        }
        let requested = str_input(input, "model");
        let model = match requested.as_deref() {
            Some("inherit") => owner.is_none().then(|| self.ctx.model.clone()),
            Some(requested) => Some(canonical_model(&self.ctx.scope, requested)),
            None => None,
        };
        let launch = PendingLaunch {
            model: model.filter(|_| self.subagents.pending_model(tool_use_id).is_none()),
            effort: str_input(input, "effort"),
            owner_tool_use_id: owner.map(str::to_owned),
        };
        if launch.model.is_some() || launch.effort.is_some() || launch.owner_tool_use_id.is_some() {
            self.subagents.remember_launch(tool_use_id, launch);
        }
    }

    /// The `task_*` system frames of subagents.
    pub(crate) fn on_task_frame(&mut self, message: &Value) -> Vec<Event> {
        let Some(task_id) = message["task_id"].as_str().map(str::to_owned) else {
            return Vec::new();
        };
        let tool_use_id = message["tool_use_id"].as_str().map(str::to_owned);
        match message["subtype"].as_str() {
            Some("task_started") => {
                if is_non_subagent_task(message) {
                    self.ignored_tasks.insert(task_id);
                    return Vec::new();
                }
                let launch = tool_use_id
                    .as_deref()
                    .and_then(|id| self.subagents.take_launch(id))
                    .unwrap_or_default();
                let owner = launch
                    .owner_tool_use_id
                    .as_deref()
                    .and_then(|id| self.subagent_by_tool_use(id))
                    .map(Subagent::task_id);
                if message["is_backgrounded"] == true && !self.subagents.nested.contains(&task_id) {
                    self.subagents.wake.backgrounded.insert(task_id.clone());
                }
                // Nested subagents default to their owner's model.
                let model = launch.model.or_else(|| {
                    owner
                        .as_ref()
                        .and_then(|owner| self.subagents.by_task.get(owner))
                        .and_then(|owner| owner.task["model"].as_str().map(str::to_owned))
                });
                self.recover_resumed(&task_id, tool_use_id.as_deref(), message);
                if let Some(call) = self.subagents.watched.start_skill(message) {
                    self.subagents
                        .task_by_tool_use
                        .insert(call, task_id.clone());
                }
                let workflow = message["task_type"] == WORKFLOW_TASK_TYPE;
                self.update_subagent(Update {
                    workflow_frame: workflow.then(|| message.clone()),
                    workflow_name: super::claude_transcripts::named(&message["workflow_name"])
                        .filter(|_| workflow)
                        .map(str::to_owned),
                    task_id,
                    tool_use_id,
                    prompt: message["prompt"].as_str().map(str::to_owned),
                    title: message["description"].as_str().map(str::to_owned),
                    model,
                    effort: launch.effort,
                    owner,
                    native_task_type: message["task_type"].as_str().map(str::to_owned),
                    status: "running",
                    reopen: true,
                    native_run_id: message["run_id"].as_str().map(str::to_owned),
                    ..Update::default()
                })
            }
            Some("task_progress") => {
                let progress = message["description"]
                    .as_str()
                    .unwrap_or_default()
                    .trim()
                    .to_owned();
                let telemetry = super::claude_workflows::has_snapshot(message);
                let coordinates = self
                    .subagents
                    .task(&task_id)
                    .is_some_and(|subagent| subagent.task["workflow"].is_object());
                if !(telemetry || (!progress.is_empty() && !coordinates))
                    || self.ignored_tasks.contains(&task_id)
                {
                    return Vec::new();
                }
                self.update_subagent(Update {
                    task_id,
                    tool_use_id,
                    progress: (!progress.is_empty()).then_some(progress),
                    workflow_frame: Some(message.clone()),
                    status: "running",
                    ..Update::default()
                })
            }
            Some("task_notification") => {
                let applied = message["uuid"]
                    .as_str()
                    .is_some_and(|uuid| self.subagents.applied.remove(uuid));
                if applied || self.ignored_tasks.contains(&task_id) {
                    return Vec::new();
                }
                let status = super::claude_wake::task_outcome(message["status"].as_str());
                // A backgrounded subagent's end wakes the root once its turn is over.
                if self.subagents.wake.backgrounded.remove(&task_id) && !self.continuation {
                    let registered = self.subagents.by_task.get(&task_id);
                    let report = super::notification::Report {
                        kind: "subagent",
                        label: registered
                            .and_then(|subagent| subagent.task["title"].as_str())
                            .map(str::to_owned),
                        outcome: status,
                        child_thread_id: registered.map(|subagent| subagent.child.thread.clone()),
                        exit_code: None,
                    };
                    self.subagents.wake.record(&task_id, report);
                }
                // A forked skill's summary is only its name; its last reply is the report.
                let result = if self.subagents.watched.is_skill(&task_id) {
                    self.subagents.watched.forget_skill(&task_id);
                    self.subagents
                        .task(&task_id)
                        .and_then(|subagent| subagent.last_assistant_text.clone())
                } else {
                    message["summary"].as_str().map(str::to_owned)
                };
                self.update_subagent(Update {
                    task_id,
                    tool_use_id,
                    result,
                    workflow_frame: Some(message.clone()),
                    status,
                    ..Update::default()
                })
            }
            _ => Vec::new(),
        }
    }

    /// `recoverResumedClaudeSubagent`: a resumed subagent's frames name the call that launched it,
    /// while its `task_started` names the SendMessage call. A server that restarted since learns
    /// the launch from the CLI's records.
    fn recover_resumed(&mut self, task_id: &str, tool_use_id: Option<&str>, message: &Value) {
        let Some(tool_use_id) = tool_use_id else {
            return;
        };
        let called = self.tools.contains_key(tool_use_id)
            || self.subagents.tool_calls.contains_key(tool_use_id);
        if !called || self.subagents.by_task.contains_key(task_id) {
            return;
        }
        let Some(launch) = self
            .subagents
            .transcripts
            .as_ref()
            .and_then(|transcripts| transcripts.launch_tool_use(task_id))
            .filter(|launch| launch != tool_use_id)
        else {
            return;
        };
        let now = now_iso();
        let native_item_id = format!("task:{task_id}");
        let node_id = ids::provider_node(DRIVER, &native_item_id);
        let child_thread_id =
            subagent_thread_id(&format!("{}:{task_id}", self.ctx.provider_thread_id));
        let task = json!({
            "id": node_id,
            "threadId": self.ctx.thread_id,
            "runId": self.ctx.run_id,
            "parentNodeId": self.ctx.root_node_id,
            "origin": "provider_native",
            "createdBy": "agent",
            "driver": DRIVER,
            "providerInstanceId": self.ctx.instance_id,
            "providerThreadId": null,
            "childThreadId": child_thread_id,
            "nativeTaskRef": native_ref(task_id),
            "prompt": "",
            "title": message["description"],
            "model": null,
            "result": null,
            "status": "completed",
            "startedAt": now,
            "completedAt": now,
            "updatedAt": now,
        });
        self.subagents.by_task.insert(
            task_id.to_owned(),
            Subagent {
                task: crate::orchestration::delegation::canonical_subagent(task),
                native_task_type: None,
                root_node_id: self.ctx.root_node_id.clone(),
                child: ChildThread {
                    thread: child_thread_id,
                    root: ids::provider_node(DRIVER, &format!("{native_item_id}:thread-root")),
                },
                turn_item_id: ids::provider_turn_item(
                    DRIVER,
                    &format!("{native_item_id}:subagent"),
                ),
                provider_turn_id: self.ctx.provider_turn_id(),
                run_tool_use_id: Some(launch.clone()),
                child_thread: None,
                effort: None,
                result_native_item_id: format!("{native_item_id}:result"),
                last_assistant_text: None,
                last_assistant_message_id: None,
            },
        );
        self.subagents
            .task_by_tool_use
            .insert(launch, task_id.to_owned());
    }

    /// The run of a running subagent whose effort only its transcript can tell.
    pub(crate) fn effort_to_follow(&self, message: &Value) -> Option<(String, String)> {
        if message["type"] != "system" || message["subtype"] != "task_started" {
            return None;
        }
        let task_id = message["task_id"].as_str()?;
        let subagent = self.subagents.by_task.get(task_id)?;
        (subagent.running() && subagent.reads_effort())
            .then(|| subagent.task["runId"].as_str())
            .flatten()
            .map(|run| (task_id.to_owned(), run.to_owned()))
    }

    /// A followed subagent's effort, unless it settled or moved to another run meanwhile.
    pub(crate) fn on_followed_effort(&mut self, message: &Value) -> Vec<Event> {
        let task_id = message["task_id"].as_str().unwrap_or_default().to_owned();
        let current = self
            .subagents
            .by_task
            .get(&task_id)
            .is_some_and(|subagent| {
                subagent.running() && subagent.task["runId"] == message["run_id"]
            });
        if !current {
            return Vec::new();
        }
        self.update_subagent(Update {
            task_id,
            effort: message["effort"].as_str().map(str::to_owned),
            status: "running",
            ..Update::default()
        })
    }

    /// `transcriptModel` for the turn's ended subagents: a foreground one whose replies were never
    /// streamed leaves no model on any frame.
    pub(crate) fn models_from_transcripts(&mut self) -> Vec<Event> {
        let Some(transcripts) = self.subagents.transcripts.clone() else {
            return Vec::new();
        };
        let mut unnamed: Vec<(String, String, &'static str)> = self
            .turn_subagent_tasks
            .iter()
            .filter_map(|task| Some((task, self.subagents.by_task.get(task)?)))
            .filter(|(_, subagent)| subagent.task["model"].is_null())
            .filter_map(|(task, subagent)| {
                let status = match subagent.task["status"].as_str()? {
                    "completed" => "completed",
                    "failed" => "failed",
                    "cancelled" => "cancelled",
                    _ => return None,
                };
                let started = str_field(&subagent.task, "startedAt").unwrap_or_default();
                Some((started.to_owned(), task.clone(), status))
            })
            .collect();
        unnamed.sort();
        unnamed
            .into_iter()
            .filter_map(|(_, task, status)| Some((transcripts.model(&task)?, task, status)))
            .flat_map(|(model, task_id, status)| {
                self.update_subagent(Update {
                    task_id,
                    model: Some(canonical_model(&self.ctx.scope, &model)),
                    status,
                    ..Update::default()
                })
            })
            .collect()
    }

    /// The model a subagent's assistant frame reports (`canonicalClaudeSubagentModel`).
    pub(crate) fn on_subagent_model(&mut self, parent: &str, model: Option<&str>) -> Vec<Event> {
        let Some(model) = model
            .map(str::trim)
            .filter(|model| !model.is_empty() && *model != "<synthetic>")
            .map(|model| canonical_model(&self.ctx.scope, model))
        else {
            return Vec::new();
        };
        match self.subagent_by_tool_use(parent).cloned() {
            None => {
                self.subagents.remember_launch(
                    parent,
                    PendingLaunch {
                        model: Some(model),
                        ..PendingLaunch::default()
                    },
                );
                Vec::new()
            }
            Some(subagent) if subagent.running() && subagent.task["model"] != model.as_str() => {
                self.update_subagent(Update {
                    task_id: subagent.task_id(),
                    tool_use_id: Some(parent.to_owned()),
                    model: Some(model),
                    status: "running",
                    ..Update::default()
                })
            }
            Some(_) => Vec::new(),
        }
    }

    /// Holds a subagent frame until its task starts; true when it was held.
    pub(crate) fn hold_subagent_frame(&mut self, parent: &str, message: &Value) -> bool {
        if self.subagent_by_tool_use(parent).is_some() {
            return false;
        }
        self.subagents.buffer_frame(parent, message);
        true
    }

    /// A tool call a subagent made (`startSubagentToolCall`).
    pub(crate) fn start_child_tool(
        &mut self,
        parent: &str,
        id: &str,
        mut tool: Tool,
    ) -> Vec<Event> {
        if self.subagents.tool_calls.contains_key(id) {
            return Vec::new();
        }
        let Some(subagent) = self.subagent_by_tool_use(parent) else {
            return Vec::new();
        };
        tool = tool.on(&subagent.child);
        let events = self.tool_artifacts(id, &tool, "running");
        self.subagents.tool_calls.insert(id.to_owned(), tool);
        events
    }

    /// A subagent's reply and thinking on its child thread.
    pub(crate) fn on_subagent_assistant(&mut self, parent: &str, message: &Value) -> Vec<Event> {
        let Some(subagent) = self.subagent_by_tool_use(parent).cloned() else {
            return Vec::new();
        };
        let task_id = subagent.task_id();
        let uuid = message["uuid"].as_str().unwrap_or_default().to_owned();
        let content = message["message"]["content"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        let now = now_iso();
        let mut events = self.child_thinking(&subagent.child, message, &now);
        let text: String = content
            .iter()
            .filter(|block| block["type"] == "text")
            .filter_map(|block| block["text"].as_str())
            .collect();
        if text.is_empty() {
            return events;
        }
        self.subagents
            .note_reply(&task_id, message["message"]["id"].as_str(), &text);
        events.extend(self.conversation_message(
            &subagent.child,
            &uuid,
            None,
            "assistant",
            &text,
            None,
            &now,
        ));
        events
    }

    /// `emitSubagentThinking`.
    pub(crate) fn child_thinking(
        &self,
        child: &ChildThread,
        message: &Value,
        at: &str,
    ) -> Vec<Event> {
        let uuid = message["uuid"].as_str().unwrap_or_default();
        message["message"]["content"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|block| block["type"] == "thinking")
            .filter_map(|block| block["thinking"].as_str())
            .filter(|text| !text.trim().is_empty())
            .enumerate()
            .map(|(index, text)| {
                let native = format!("{uuid}:thinking:{index}");
                let item = json!({
                    "id": ids::provider_turn_item(DRIVER, &native),
                    "threadId": child.thread,
                    "runId": null,
                    "nodeId": child.root,
                    "providerThreadId": null,
                    "providerTurnId": null,
                    "nativeItemRef": native_ref(&native),
                    "parentItemId": null,
                    "ordinal": 0,
                    "type": "reasoning",
                    "title": "Thinking",
                    "text": text,
                    "streaming": false,
                    "status": "completed",
                    "startedAt": at,
                    "completedAt": at,
                    "updatedAt": at,
                });
                self.child_event(&child.thread, "turn-item.updated", &child.root, item)
            })
            .collect()
    }

    /// `emitSubagentConversationMessage`.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn conversation_message(
        &self,
        child: &ChildThread,
        native_item_id: &str,
        sender: Option<&str>,
        role: &str,
        text: &str,
        workflow_script: Option<bool>,
        now: &str,
    ) -> Vec<Event> {
        let message_id = ids::provider_message(DRIVER, native_item_id);
        let mut message = json!({
            "createdBy": "agent",
            "creationSource": "provider",
            "id": message_id,
            "threadId": child.thread,
            "runId": null,
            "nodeId": child.root,
            "role": role,
        });
        if role == "user" {
            if let Some(sender) = sender {
                message["senderThreadId"] = json!(sender);
            }
            if let Some(script) = workflow_script {
                message["workflowScript"] = json!(script);
            }
        }
        for (key, value) in [
            ("text", json!(text)),
            ("attachments", json!([])),
            ("streaming", json!(false)),
            ("createdAt", json!(now)),
            ("updatedAt", json!(now)),
        ] {
            message[key] = value;
        }
        let mut item = json!({
            "id": ids::provider_turn_item(DRIVER, native_item_id),
            "threadId": child.thread,
            "runId": null,
            "nodeId": child.root,
            "providerThreadId": null,
            "providerTurnId": null,
            "nativeItemRef": native_ref(native_item_id),
            "parentItemId": null,
            "ordinal": 0,
            "status": "completed",
            "title": null,
            "startedAt": now,
            "completedAt": now,
            "updatedAt": now,
            "messageId": message_id,
            "text": text,
        });
        if role == "user" {
            item["createdBy"] = json!("agent");
            item["creationSource"] = json!("provider");
            item["type"] = json!("user_message");
            if let Some(sender) = sender {
                item["senderThreadId"] = json!(sender);
            }
            if let Some(script) = workflow_script {
                item["workflowScript"] = json!(script);
            }
            item["inputIntent"] = json!("turn_start");
            item["attachments"] = json!([]);
        } else {
            item["type"] = json!("assistant_message");
            item["streaming"] = json!(false);
        }
        vec![
            self.child_event(&child.thread, "message.updated", &child.root, message),
            self.child_event(&child.thread, "turn-item.updated", &child.root, item),
        ]
    }

    /// A root tool result for an `Agent` call; `None` when the call launched no subagent.
    pub(crate) fn settle_subagent_call(
        &mut self,
        tool_use_id: &str,
        is_error: bool,
        output: Option<&Value>,
    ) -> Option<Vec<Event>> {
        let subagent = self.subagent_by_tool_use(tool_use_id)?.clone();
        if !result_settles(is_error, output) {
            return Some(Vec::new());
        }
        let result = result_text(output);
        Some(self.update_subagent(Update {
            task_id: subagent.task_id(),
            tool_use_id: Some(tool_use_id.to_owned()),
            result: (!result.is_empty()).then_some(result),
            status: if is_error { "failed" } else { "completed" },
            ..Update::default()
        }))
    }

    /// The answer to a workflow's background launch names its files.
    pub(crate) fn workflow_launched(
        &mut self,
        tool_use_id: &str,
        output: Option<&Value>,
    ) -> Vec<Event> {
        let Some(handles) = super::claude_workflows::run_handles(output) else {
            return Vec::new();
        };
        let Some(task_id) = self
            .subagent_by_tool_use(tool_use_id)
            .map(Subagent::task_id)
        else {
            return Vec::new();
        };
        self.update_subagent(Update {
            task_id,
            tool_use_id: Some(tool_use_id.to_owned()),
            run_handles: Some(handles),
            status: "running",
            ..Update::default()
        })
    }

    /// Workflows end with the turn that ran them, unless it completed.
    pub(crate) fn end_workflows(&mut self, status: &str) -> Vec<Event> {
        let status = if status == "failed" {
            "failed"
        } else {
            "cancelled"
        };
        self.running_workflows()
            .into_iter()
            .flat_map(|task_id| {
                self.update_subagent(Update {
                    task_id,
                    status,
                    ..Update::default()
                })
            })
            .collect()
    }

    /// The workflows this run started that still run, oldest first.
    pub(crate) fn running_workflows(&self) -> Vec<String> {
        let mut running: Vec<(&str, &String)> = self
            .subagents
            .by_task
            .iter()
            .filter(|(_, subagent)| {
                subagent.running()
                    && subagent.task["workflow"].is_object()
                    && subagent.task["runId"] == self.ctx.run_id.as_str()
            })
            .map(|(id, subagent)| {
                (
                    str_field(&subagent.task, "startedAt").unwrap_or_default(),
                    id,
                )
            })
            .collect();
        running.sort_unstable();
        running.into_iter().map(|(_, id)| id.clone()).collect()
    }

    /// `endSubagentsOfClosedQuery`: subagents die with the CLI, unless `buffered` holds the end one
    /// reported before it.
    pub(crate) fn end_subagents(&mut self, status: &'static str, buffered: &[Value]) -> Vec<Event> {
        let mut running: Vec<(String, String)> = self
            .subagents
            .by_task
            .iter()
            .filter(|(_, subagent)| subagent.running())
            .map(|(task, subagent)| {
                let started = str_field(&subagent.task, "startedAt").unwrap_or_default();
                (started.to_owned(), task.clone())
            })
            .collect();
        running.sort();
        let mut events = Vec::new();
        for (_, task_id) in running {
            let reported = buffered
                .iter()
                .rfind(|message| {
                    message["type"] == "system"
                        && message["task_id"] == task_id.as_str()
                        && matches!(
                            message["subtype"].as_str(),
                            Some("task_started" | "task_notification")
                        )
                })
                .filter(|message| message["subtype"] == "task_notification");
            let (status, result) = match reported {
                Some(message) => (
                    match message["status"].as_str() {
                        Some("completed") => "completed",
                        Some("stopped") => "cancelled",
                        _ => "failed",
                    },
                    str_field(message, "summary").map(str::to_owned),
                ),
                None => (status, None),
            };
            events.extend(self.update_subagent(Update {
                task_id,
                result,
                status,
                ..Update::default()
            }));
        }
        events
    }

    /// `updateClaudeSubagentNode`.
    #[allow(clippy::too_many_lines)]
    pub(crate) fn update_subagent(&mut self, input: Update) -> Vec<Event> {
        let existing = self
            .subagents
            .by_task
            .get(&input.task_id)
            .or_else(|| {
                input
                    .tool_use_id
                    .as_deref()
                    .and_then(|id| self.turn_subagent_tool_uses.get(id))
                    .and_then(|task| self.subagents.by_task.get(task))
            })
            .cloned();
        if existing.is_none() && input.status != "running" {
            return Vec::new();
        }
        let existing_running = existing.as_ref().is_some_and(Subagent::running);
        let is_reopen =
            input.reopen && existing.is_some() && !existing_running && input.status == "running";
        if existing.is_some() && !existing_running && input.status == "running" && !is_reopen {
            return Vec::new();
        }
        let resume_tool_use_id = match (&existing, &input.tool_use_id, &input.prompt) {
            (Some(existing), Some(tool_use_id), Some(_))
                if input.reopen && Some(tool_use_id) != existing.run_tool_use_id.as_ref() =>
            {
                Some(tool_use_id.clone())
            }
            _ => None,
        };
        let lifecycle_changed = existing
            .as_ref()
            .is_none_or(|existing| existing.task["status"] != input.status)
            || (input.reopen && input.status == "running");
        let now = now_iso();
        let native_item_id = format!("task:{}", input.task_id);
        let node_id = existing.as_ref().map_or_else(
            || ids::provider_node(DRIVER, &native_item_id),
            |existing| {
                str_field(&existing.task, "id")
                    .unwrap_or_default()
                    .to_owned()
            },
        );
        let child_root_node_id = existing.as_ref().map_or_else(
            || ids::provider_node(DRIVER, &format!("{native_item_id}:thread-root")),
            |existing| existing.child.root.clone(),
        );
        let child_thread_id = existing.as_ref().map_or_else(
            || {
                subagent_thread_id(&format!(
                    "{}:{}",
                    self.ctx.provider_thread_id, input.task_id
                ))
            },
            |existing| existing.child.thread.clone(),
        );
        let prior_task = existing.as_ref().map(|existing| {
            let mut task = existing.task.clone();
            if is_reopen && let Value::Object(fields) = &mut task {
                fields.remove("progress");
                fields.insert("result".into(), Value::Null);
            }
            task
        });
        let workflow = super::claude_workflows::merge_progress(
            prior_task.as_ref().and_then(|task| task.get("workflow")),
            input.workflow_name.as_deref(),
            input.run_handles.as_ref(),
            input.workflow_frame.as_ref(),
            &child_thread_id,
        );
        // An unstated effort stays unknown until the transcript reports it: a custom agent
        // definition may override the owner's.
        let effort = match &existing {
            None => input.effort.clone(),
            Some(existing) => existing
                .effort
                .clone()
                .or_else(|| input.effort.clone())
                .or_else(|| {
                    (lifecycle_changed && input.status != "running" && existing.reads_effort())
                        .then_some(self.subagents.transcripts.as_ref())
                        .flatten()
                        .and_then(|transcripts| transcripts.effort(&input.task_id))
                }),
        };
        let model = input
            .model
            .clone()
            .map(Value::String)
            .or_else(|| prior_task.as_ref().map(|task| task["model"].clone()))
            .unwrap_or(Value::Null);
        let moves_to_current_run = input.reopen && input.status == "running" && existing.is_some();
        let mut task = prior_task.clone().unwrap_or_else(|| {
            json!({
                "id": node_id,
                "threadId": self.ctx.thread_id,
                "runId": self.ctx.run_id,
                "parentNodeId": input.owner.as_ref()
                    .and_then(|owner| self.subagents.by_task.get(owner))
                    .map_or_else(|| json!(self.ctx.root_node_id), |owner| owner.task["id"].clone()),
                "origin": "provider_native",
                "createdBy": "agent",
                "driver": DRIVER,
                "providerInstanceId": self.ctx.instance_id,
                "providerThreadId": null,
                "childThreadId": child_thread_id,
                "nativeTaskRef": native_ref(&input.task_id),
                "prompt": input.prompt.clone().unwrap_or_default(),
                "title": input.title,
                "model": input.model,
                "result": null,
                "startedAt": now,
            })
        });
        task["status"] = json!(input.status);
        if moves_to_current_run {
            task["runId"] = json!(self.ctx.run_id);
        }
        if let Some(prompt) = &input.prompt {
            task["prompt"] = json!(prompt);
        }
        if let Some(title) = &input.title {
            task["title"] = json!(title);
        }
        task["model"] = model.clone();
        if existing
            .as_ref()
            .is_none_or(|existing| existing.task.get("modelSelection").is_some())
        {
            let model = model
                .as_str()
                .filter(|m| !m.is_empty())
                .unwrap_or(&self.ctx.model);
            task["modelSelection"] = model_selection(
                &self.ctx.scope,
                &self.ctx.instance_id,
                model,
                effort.as_deref(),
            );
        }
        if let Some(progress) = &input.progress {
            task["progress"] = json!(progress);
        }
        if let Some(workflow) = &workflow {
            task["workflow"] = workflow.clone();
        }
        if let Some(result) = &input.result {
            task["result"] = json!(result);
        }
        if is_reopen {
            task["startedAt"] = json!(now);
        }
        task["completedAt"] = if input.status == "running" {
            Value::Null
        } else {
            prior_task
                .as_ref()
                .map(|task| task["completedAt"].clone())
                .filter(|at| !at.is_null())
                .unwrap_or_else(|| json!(now))
        };
        task["updatedAt"] = json!(now);
        let task = crate::orchestration::delegation::canonical_subagent(task);
        let mut subagent = Subagent {
            task: task.clone(),
            native_task_type: input
                .native_task_type
                .clone()
                .or_else(|| existing.as_ref().and_then(|e| e.native_task_type.clone())),
            root_node_id: existing
                .as_ref()
                .map_or_else(|| self.ctx.root_node_id.clone(), |e| e.root_node_id.clone()),
            child: ChildThread {
                thread: child_thread_id.clone(),
                root: child_root_node_id.clone(),
            },
            turn_item_id: existing.as_ref().map_or_else(
                || ids::provider_turn_item(DRIVER, &format!("{native_item_id}:subagent")),
                |e| e.turn_item_id.clone(),
            ),
            provider_turn_id: match &existing {
                Some(existing) if !moves_to_current_run => existing.provider_turn_id.clone(),
                _ => self.ctx.provider_turn_id(),
            },
            run_tool_use_id: match &existing {
                None => input.tool_use_id.clone(),
                Some(existing) => resume_tool_use_id
                    .clone()
                    .or_else(|| existing.run_tool_use_id.clone()),
            },
            child_thread: existing.as_ref().and_then(|e| e.child_thread.clone()),
            effort: effort.clone(),
            result_native_item_id: match (&existing, &input.native_run_id) {
                (None, _) => format!("{native_item_id}:result"),
                (Some(_), Some(run)) if is_reopen => format!("{native_item_id}:result:{run}"),
                (Some(existing), _) => existing.result_native_item_id.clone(),
            },
            last_assistant_text: if input.reopen {
                None
            } else {
                existing
                    .as_ref()
                    .and_then(|e| e.last_assistant_text.clone())
            },
            last_assistant_message_id: if input.reopen {
                None
            } else {
                existing
                    .as_ref()
                    .and_then(|e| e.last_assistant_message_id.clone())
            },
        };
        self.subagents.running.set(
            &input.task_id,
            (input.status == "running")
                .then(|| task["runId"].as_str())
                .flatten(),
        );
        self.subagents.running.set_workflow(
            &input.task_id,
            input.status == "running" && workflow.is_some(),
        );
        let mut events = Vec::new();
        if existing.is_some() && input.status != "running" {
            let open: Vec<String> = self
                .subagents
                .tool_calls
                .iter()
                .filter(|(_, tool)| {
                    tool.child
                        .as_ref()
                        .is_some_and(|(thread, _)| *thread == child_thread_id)
                })
                .map(|(id, _)| id.clone())
                .collect();
            let status = if input.status == "cancelled" {
                "interrupted"
            } else {
                "failed"
            };
            for id in open {
                if let Some(tool) = self.subagents.tool_calls.remove(&id) {
                    events.extend(self.tool_artifacts(&id, &tool, status));
                }
            }
        }
        // Node applies a running subagent's frame read while the root was idle to the settled
        // turn (`settledTurnForSubagentFrame`), so it counts for no later turn. A workflow's end
        // waits for the turn it wakes.
        let counts = self.event_run.is_none()
            || !self.idle_frame
            || (workflow.is_some() && input.status != "running");
        if counts {
            self.turn_subagent_tasks.insert(input.task_id.clone());
        }
        if let Some(tool_use_id) = &input.tool_use_id {
            if counts {
                self.turn_subagent_tool_uses
                    .insert(tool_use_id.clone(), input.task_id.clone());
            }
            self.subagents
                .task_by_tool_use
                .insert(tool_use_id.clone(), input.task_id.clone());
        }
        if subagent.child_thread.is_none() {
            let workflow_title = workflow.as_ref().map(|workflow| {
                let name = workflow["name"].as_str().or_else(|| task["title"].as_str());
                format!("Workflow · {}", name.unwrap_or("Untitled"))
            });
            let title = crate::orchestration::delegation::subagent_thread_title(
                str_field(&self.app_thread, "title").unwrap_or_default(),
                workflow_title.as_deref().or_else(|| task["title"].as_str()),
                task["prompt"].as_str().unwrap_or_default(),
                i64::try_from(self.turn_subagent_tasks.len()).unwrap_or(i64::MAX),
            );
            let selection = if task["modelSelection"].is_object() {
                task["modelSelection"].clone()
            } else {
                self.run_model_selection.clone()
            };
            let child = super::codex_subagents::subagent_child_thread(
                &self.app_thread,
                &child_thread_id,
                &node_id,
                None,
                &self.ctx.instance_id,
                selection,
                &title,
                &now,
            );
            let created = self.child_event(
                &child_thread_id,
                "thread.created",
                &self.ctx.root_node_id,
                child.clone(),
            );
            // Recovery cannot tell whether the child thread was already persisted.
            events.push(if existing.is_some() {
                created.create_only()
            } else {
                created
            });
            subagent.child_thread = Some(child);
        }
        let task_thread = str_field(&task, "threadId").unwrap_or_default().to_owned();
        let node = |status: &str, completed_at: &Value| {
            json!({
                "id": node_id,
                "threadId": task["threadId"],
                "runId": task["runId"],
                "parentNodeId": task["parentNodeId"],
                "rootNodeId": subagent.root_node_id,
                "kind": "subagent",
                "status": status,
                "countsForRun": false,
                "providerThreadId": self.ctx.provider_thread_id,
                "providerTurnId": self.ctx.provider_turn_id(),
                "nativeItemRef": native_ref(&input.task_id),
                "runtimeRequestId": null,
                "checkpointScopeId": null,
                "startedAt": task["startedAt"],
                "completedAt": completed_at,
            })
        };
        if lifecycle_changed {
            events.push(self.child_event(
                &task_thread,
                "node.updated",
                &node_id,
                node(input.status, &task["completedAt"]),
            ));
        }
        events.push(self.child_event(&task_thread, "subagent.updated", &node_id, task.clone()));
        if lifecycle_changed {
            events.push(self.child_event(
                &child_thread_id,
                "node.updated",
                &child_root_node_id,
                json!({
                    "id": child_root_node_id,
                    "threadId": child_thread_id,
                    "runId": null,
                    "parentNodeId": null,
                    "rootNodeId": child_root_node_id,
                    "kind": "root_turn",
                    "status": input.status,
                    "countsForRun": false,
                    "providerThreadId": null,
                    "providerTurnId": null,
                    "nativeItemRef": task["nativeTaskRef"],
                    "runtimeRequestId": null,
                    "checkpointScopeId": null,
                    "startedAt": task["startedAt"],
                    "completedAt": task["completedAt"],
                }),
            ));
        }
        let prompt_item = match (&existing, &resume_tool_use_id) {
            (None, _) => Some(format!("{native_item_id}:prompt")),
            (Some(_), Some(resume)) => Some(format!("{native_item_id}:prompt:{resume}")),
            (Some(_), None) => None,
        };
        if let Some(prompt_item) = prompt_item {
            let thread_id = self.ctx.thread_id.clone();
            events.extend(self.conversation_message(
                &subagent.child,
                &prompt_item,
                Some(&thread_id),
                "user",
                task["prompt"].as_str().unwrap_or_default(),
                existing.is_none().then_some(workflow.is_some()),
                &now,
            ));
        }
        if workflow.is_some() {
            self.subagents
                .by_task
                .insert(input.task_id.clone(), subagent.clone());
            events.extend(self.project_members(&input.task_id, false));
            if let Some(shown) = self.subagents.task(&input.task_id) {
                subagent.task.clone_from(&shown.task);
            }
        }
        let mut item = json!({
            "id": subagent.turn_item_id,
            "threadId": task["threadId"],
            "runId": task["runId"],
            "nodeId": task["id"],
            "providerThreadId": self.ctx.provider_thread_id,
            "providerTurnId": subagent.provider_turn_id,
            "nativeItemRef": task["nativeTaskRef"],
            "parentItemId": null,
            "ordinal": 0,
            "status": task["status"],
            "title": task["title"],
            "startedAt": task["startedAt"],
            "completedAt": task["completedAt"],
            "updatedAt": task["updatedAt"],
            "type": "subagent",
            "subagentId": task["id"],
            "origin": task["origin"],
            "driver": task["driver"],
            "providerInstanceId": task["providerInstanceId"],
            "childThreadId": task["childThreadId"],
            "prompt": task["prompt"],
        });
        if let Some(progress) = task.get("progress") {
            item["progress"] = progress.clone();
        }
        item["result"] = task["result"].clone();
        events.push(self.child_event(&task_thread, "turn-item.updated", &node_id, item));
        // The ended run that launched it stops ingesting once its last subagent item settles.
        if let Some(run) = self.event_run.clone()
            && input.status != "running"
            && task["runId"] == run.as_str()
            && !self.subagents.by_task.iter().any(|(id, other)| {
                *id != input.task_id && other.running() && other.task["runId"] == run.as_str()
            })
        {
            self.subagents.by_task.insert(input.task_id, subagent);
            self.subagents.closed_runs.insert(run);
            return events;
        }
        let normalize = |text: &str| text.trim().to_owned();
        let shown = input.status == "completed"
            && input.result.as_deref().is_some_and(|result| {
                normalize(subagent.last_assistant_text.as_deref().unwrap_or_default())
                    == normalize(result)
            });
        if let Some(result) = input.result.as_deref()
            && !result.trim().is_empty()
            && input.status != "running"
            && !shown
        {
            let native = subagent.result_native_item_id.clone();
            events.extend(self.conversation_message(
                &subagent.child,
                &native,
                None,
                "assistant",
                result,
                None,
                &now,
            ));
        }
        self.subagents.by_task.insert(input.task_id, subagent);
        events
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn result_text_drops_framing_and_trailers() {
        let output = json!({"content": [{"type": "text", "text":
            "NESTED_LEAF_OK\nagentId: a1b2 (use SendMessage with to: 'a1b2' to continue this agent)"}]});
        assert_eq!(result_text(Some(&output)), "NESTED_LEAF_OK");
        let framed = json!(
            "[Subagent hand-back] The text below is the final report of a subagent you launched. The report follows:\n  line one\n  line two"
        );
        assert_eq!(result_text(Some(&framed)), "line one\nline two");
        assert!(!result_settles(
            false,
            Some(&json!({"isAsync": true, "status": "async_launched"}))
        ));
    }
}
