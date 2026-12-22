//! Claude Code workflows (`claudeWorkflowProgress.ts`, `projectClaudeWorkflowMembers`) and forked
//! skills (`followForkedSkillTranscript`). A workflow's coordinator is a subagent; its members show
//! as subagents of the coordinator's child thread. Neither a member's nor a running fork's messages
//! are on the stream, so both are read from the transcripts Claude Code writes.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::PathBuf;
use std::time::Duration;

use serde_json::{Map, Value, json};

use super::claude_adapter::{ClaudeTurn, DRIVER, Tool, root_text};
use super::claude_subagents::{ChildThread, WORKFLOW_TASK_TYPE, native_ref, subagent_thread_id};
use super::claude_transcripts::{Cursor, FLUSH, Metadata, named};
use crate::orchestration::sink::Event;
use crate::orchestration::{ids, str_field};
use crate::time::{format_iso, now_iso, now_ms, parse_iso};

/// `OrchestrationV2WorkflowAgent` in schema order.
const AGENT_FIELDS: [&str; 19] = [
    "index",
    "label",
    "agentId",
    "childThreadId",
    "state",
    "phaseIndex",
    "phaseTitle",
    "model",
    "effort",
    "speed",
    "attempt",
    "totalTokens",
    "toolCalls",
    "durationMs",
    "queuedAt",
    "startedAt",
    "completedAt",
    "prompt",
    "result",
];

/// The latest instant a JavaScript date holds.
const MAX_TIMESTAMP: i64 = 8_640_000_000_000_000;

fn count(value: &Value) -> Option<i64> {
    let count = value.as_i64().or_else(|| {
        value
            .as_f64()
            .filter(|n| n.fract() == 0.0)
            .map(|n| n as i64)
    })?;
    (0..=9_007_199_254_740_991)
        .contains(&count)
        .then_some(count)
}

fn timestamp(value: &Value) -> Option<i64> {
    count(value).filter(|ms| *ms <= MAX_TIMESTAMP)
}

fn text(value: &Value) -> Option<Value> {
    named(value).map(|text| json!(text))
}

/// `hasClaudeWorkflowSnapshot`.
pub(crate) fn has_snapshot(message: &Value) -> bool {
    message["workflow_progress"]
        .as_array()
        .is_some_and(|entries| !entries.is_empty())
}

/// `parseClaudeWorkflowRunHandles`: only a background launch's answer names the run's files.
pub(crate) fn run_handles(output: Option<&Value>) -> Option<Value> {
    let output = output.filter(|output| named(&output["taskType"]) == Some(WORKFLOW_TASK_TYPE))?;
    let handles: Map<String, Value> = ["runId", "transcriptDir", "scriptPath"]
        .into_iter()
        .filter_map(|key| Some((key.to_owned(), text(&output[key])?)))
        .collect();
    (!handles.is_empty()).then_some(Value::Object(handles))
}

fn parse_agent(entry: &Value) -> Option<Map<String, Value>> {
    let mut agent = Map::new();
    agent.insert("index".into(), json!(count(&entry["index"])?));
    agent.insert("label".into(), text(&entry["label"])?);
    let started_at = timestamp(&entry["startedAt"]);
    // Claude marks members `start` when it schedules them; they run once a slot sets startedAt.
    let state = match named(&entry["state"]) {
        Some("queued") => "queued",
        Some("start") if started_at.is_none() => "queued",
        Some("done") => "completed",
        Some("error") => "failed",
        _ => "running",
    };
    agent.insert("state".into(), json!(state));
    let ended = matches!(state, "completed" | "failed");
    let preview = |key: &str| {
        entry[key]
            .as_str()
            .filter(|text| !text.is_empty())
            .map(|text| json!(text))
    };
    for (key, value) in [
        ("agentId", text(&entry["agentId"])),
        ("phaseIndex", count(&entry["phaseIndex"]).map(Value::from)),
        ("phaseTitle", text(&entry["phaseTitle"])),
        ("model", text(&entry["model"])),
        ("attempt", count(&entry["attempt"]).map(Value::from)),
        ("totalTokens", count(&entry["tokens"]).map(Value::from)),
        ("toolCalls", count(&entry["toolCalls"]).map(Value::from)),
        ("durationMs", count(&entry["durationMs"]).map(Value::from)),
        ("queuedAt", timestamp(&entry["queuedAt"]).map(Value::from)),
        ("startedAt", started_at.map(Value::from)),
        (
            "completedAt",
            timestamp(&entry["lastProgressAt"])
                .filter(|_| ended)
                .map(Value::from),
        ),
        ("prompt", preview("promptPreview")),
        ("result", preview("resultPreview")),
    ] {
        if let Some(value) = value {
            agent.insert(key.into(), value);
        }
    }
    Some(agent)
}

/// A member's record after a snapshot: a late one never moves it back.
fn merge_agent(
    prior: Option<&Map<String, Value>>,
    agent: Map<String, Value>,
) -> Map<String, Value> {
    let Some(prior) = prior else {
        return agent;
    };
    let attempt = |agent: &Map<String, Value>| agent.get("attempt").and_then(Value::as_i64);
    let before = attempt(prior).unwrap_or(1);
    let now = attempt(&agent).unwrap_or(before);
    if now < before {
        return prior.clone();
    }
    let state = |agent: &Map<String, Value>| agent["state"].as_str().map(str::to_owned);
    let restarted = now > before;
    let regressed = !restarted
        && match state(prior).as_deref() {
            Some("completed" | "failed") => state(&agent) != state(prior),
            Some("running") => state(&agent).as_deref() == Some("queued"),
            _ => false,
        };
    let (mut merged, over) = if regressed {
        (agent, prior.clone())
    } else if restarted {
        let phase = ["phaseIndex", "phaseTitle"]
            .into_iter()
            .filter_map(|key| Some((key.to_owned(), prior.get(key)?.clone())))
            .collect();
        (phase, agent)
    } else {
        (prior.clone(), agent)
    };
    merged.extend(over);
    merged
}

/// `mergeClaudeWorkflowProgress`: `None` without any sign of a workflow, as progress frames omit
/// the task type and ordinary subagents report usage too.
pub(crate) fn merge_progress(
    previous: Option<&Value>,
    name: Option<&str>,
    handles: Option<&Value>,
    message: Option<&Value>,
    child_thread_id: &str,
) -> Option<Value> {
    let entries = message
        .and_then(|message| message["workflow_progress"].as_array())
        .map(Vec::as_slice)
        .unwrap_or_default();
    let mut phases: BTreeMap<i64, Value> = BTreeMap::new();
    let mut agents: BTreeMap<i64, Map<String, Value>> = BTreeMap::new();
    let listed = |key: &str| {
        previous
            .and_then(|previous| previous[key].as_array())
            .into_iter()
            .flatten()
            .filter_map(|entry| Some((entry["index"].as_i64()?, entry)))
    };
    for (index, phase) in listed("phases") {
        phases.insert(index, phase.clone());
    }
    for (index, agent) in listed("agents") {
        agents.insert(index, agent.as_object().cloned().unwrap_or_default());
    }
    let mut reported = false;
    for entry in entries {
        match named(&entry["type"]) {
            Some("workflow_phase") => {
                if let (Some(index), Some(title)) = (count(&entry["index"]), text(&entry["title"]))
                {
                    reported = true;
                    phases.insert(index, json!({"index": index, "title": title}));
                }
            }
            Some("workflow_agent") => {
                if let Some(agent) = parse_agent(entry) {
                    reported = true;
                    let index = agent["index"].as_i64().unwrap_or_default();
                    let merged = merge_agent(agents.get(&index), agent);
                    agents.insert(index, merged);
                }
            }
            _ => {}
        }
    }
    if previous.is_none() && name.is_none() && handles.is_none() && !reported {
        return None;
    }
    let mut workflow = Map::new();
    let kept = |key: &str| previous.and_then(|previous| previous.get(key)).cloned();
    if let Some(name) = name.map(|name| json!(name)).or_else(|| kept("name")) {
        workflow.insert("name".into(), name);
    }
    let known = match (kept("runHandles"), handles) {
        (Some(Value::Object(mut known)), Some(Value::Object(handles))) => {
            known.extend(handles.clone());
            Some(Value::Object(known))
        }
        (known, handles) => handles.cloned().or(known),
    };
    if let Some(known) = known {
        workflow.insert("runHandles".into(), known);
    }
    workflow.insert("phases".into(), phases.into_values().collect());
    let agents = agents.into_iter().map(|(index, mut agent)| {
        // `withWorkflowMemberThreadIds`.
        agent.insert(
            "childThreadId".into(),
            json!(subagent_thread_id(&member_key(child_thread_id, index))),
        );
        let ordered: Map<String, Value> = AGENT_FIELDS
            .into_iter()
            .filter_map(|key| Some((key.to_owned(), agent.shift_remove(key)?)))
            .collect();
        Value::Object(ordered)
    });
    workflow.insert("agents".into(), agents.collect());
    for (key, usage) in [
        ("totalTokens", "total_tokens"),
        ("toolCalls", "tool_uses"),
        ("durationMs", "duration_ms"),
    ] {
        let total = message
            .and_then(|message| count(&message["usage"][usage]))
            .map(Value::from)
            .or_else(|| kept(key));
        if let Some(total) = total {
            workflow.insert(key.into(), total);
        }
    }
    Some(Value::Object(workflow))
}

fn member_key(child_thread_id: &str, index: i64) -> String {
    format!("{child_thread_id}:agent:{index}")
}

/// `isClaudeTranscriptTurnEnd`: Claude writes blocks separately, with a stop reason on the last.
fn ends_turn(line: &Value) -> bool {
    line["type"] == "assistant"
        && line["message"]["stop_reason"]
            .as_str()
            .is_some_and(|reason| reason != "tool_use")
}

/// What a workflow member showed so far (`workflowMemberStates`).
#[derive(Default)]
struct Member {
    status: String,
    attempt: i64,
    agent_id: Option<String>,
    label: String,
    prompt: String,
    model: String,
    result: Option<String>,
    created_at: String,
    started_at: Value,
    completed_at: Value,
    /// Reads made after it settled (`transcriptReadAttempts`).
    settled_reads: u8,
    final_read: bool,
    cursor: Cursor,
    metadata: Metadata,
    calls: HashMap<String, Tool>,
    text_shown: bool,
    turn_ended: bool,
    result_shown: bool,
}

/// A forked skill: the stream withholds its frames until it ends, so its transcript is shown while
/// it runs, and frames already shown are skipped when they arrive.
struct Skill {
    task_id: String,
    tool_use_id: String,
    path: Option<PathBuf>,
    cursor: Cursor,
    shown: HashSet<String>,
    turn_ended: bool,
    /// Its `task_notification`, held until its frames are in (`heldForkedSkillNotifications`).
    held: Option<Value>,
}

/// The session's workflow members and forked skills.
#[derive(Default)]
pub(crate) struct Watched {
    members: HashMap<String, Member>,
    skills: Vec<Skill>,
}

impl Watched {
    /// `claudeForkedSkillToolUseId`: the call id a forked skill's frames name.
    pub fn start_skill(&mut self, message: &Value) -> Option<String> {
        let skill = message["description"].as_str()?.trim().strip_prefix('/')?;
        if skill.is_empty()
            || message["tool_use_id"].is_string()
            || message["task_type"] != "local_agent"
            || message["spawn_depth"].as_i64().unwrap_or(1) > 1
        {
            return None;
        }
        let tool_use_id = format!("forked-command-{skill}");
        self.skills.retain(|skill| skill.tool_use_id != tool_use_id);
        self.skills.push(Skill {
            task_id: message["task_id"].as_str()?.to_owned(),
            tool_use_id: tool_use_id.clone(),
            path: None,
            cursor: Cursor::default(),
            shown: HashSet::new(),
            turn_ended: false,
            held: None,
        });
        Some(tool_use_id)
    }

    pub fn is_skill(&self, task_id: &str) -> bool {
        self.skills.iter().any(|skill| skill.task_id == task_id)
    }

    /// Whether this frame ends a forked skill whose frames are still to come.
    pub fn ends_skill(&self, message: &Value) -> bool {
        message["type"] == "system"
            && message["subtype"] == "task_notification"
            && self
                .skills
                .iter()
                .any(|skill| skill.held.is_none() && message["task_id"] == skill.task_id.as_str())
    }

    /// The report can land just after the notification.
    pub fn awaits_report(&self, message: &Value) -> bool {
        self.skills.iter().any(|skill| {
            message["task_id"] == skill.task_id.as_str()
                && skill.path.is_some()
                && !skill.turn_ended
        })
    }

    pub fn hold_skill(&mut self, message: Value) {
        if let Some(skill) = self
            .skills
            .iter_mut()
            .find(|skill| message["task_id"] == skill.task_id.as_str())
        {
            skill.held = Some(message);
        }
    }

    /// The held ends of forked skills, once `message` shows that their frames are in.
    pub fn release_skills(&mut self, message: &Value) -> Vec<Value> {
        let done = message["type"] == "result"
            || (message["type"] != "system" && super::claude_echo::is_root_turn_frame(message));
        if !done {
            return Vec::new();
        }
        self.skills
            .iter_mut()
            .filter_map(|skill| skill.held.take())
            .collect()
    }

    /// Whether the skill's transcript already showed this frame.
    pub fn shown(&self, message: &Value) -> bool {
        let (Some(parent), Some(uuid)) = (
            message["parent_tool_use_id"].as_str(),
            message["uuid"].as_str(),
        ) else {
            return false;
        };
        self.skills
            .iter()
            .any(|skill| skill.tool_use_id == parent && skill.shown.contains(uuid))
    }

    pub fn forget_skill(&mut self, task_id: &str) {
        self.skills.retain(|skill| skill.task_id != task_id);
    }
}

impl ClaudeTurn {
    /// A task's transcripts are due for a look.
    pub(crate) fn on_transcript_frame(&mut self, message: &Value) -> Vec<Event> {
        let Some(task_id) = message["task_id"].as_str() else {
            return Vec::new();
        };
        if self.subagents.watched.is_skill(task_id) {
            self.show_skill(task_id)
        } else {
            self.project_members(task_id, true)
        }
    }

    /// The running task whose transcripts are shown as they are written.
    pub(crate) fn transcript_to_poll(&self, message: &Value) -> Option<String> {
        let task_id = message["task_id"].as_str()?;
        let subagent = self.subagents.task(task_id)?;
        (subagent.running()
            && (subagent.task["workflow"].is_object() || self.subagents.watched.is_skill(task_id)))
        .then(|| task_id.to_owned())
    }

    /// `projectSubagentTranscriptLine`: a transcript line's calls, results, thinking and reply,
    /// and the reply's text.
    fn transcript_line(
        &mut self,
        child: &ChildThread,
        stop_at: Option<i64>,
        calls: &mut HashMap<String, Tool>,
        line: &Value,
    ) -> (Vec<Event>, String) {
        let at_ms = line["timestamp"]
            .as_str()
            .and_then(|at| parse_iso(at.trim()));
        let at = at_ms.map_or_else(now_iso, format_iso);
        let mut events = Vec::new();
        for (id, tool) in super::claude_adapter::child_tools(line, &at) {
            if calls.contains_key(&id) {
                continue;
            }
            let tool = tool.on(child);
            events.extend(self.tool_artifacts_at(&id, &tool, "running", &at));
            calls.insert(id, tool);
        }
        for (block, output) in super::claude_tools::result_entries(line) {
            let id = block["tool_use_id"].as_str().unwrap_or_default();
            let mut tool = calls.remove(id).unwrap_or_else(|| {
                let tool = Tool::unannounced(&block, &at).on(child);
                events.extend(self.tool_artifacts_at(id, &tool, "running", &at));
                tool
            });
            // A denial written before Stop, such as a declined approval, is not Stop's.
            let stopped = line.get("toolDenialKind").is_some()
                && stop_at.is_some_and(|stop| at_ms.unwrap_or_else(now_ms) >= stop);
            tool.completed = true;
            let status =
                super::claude_adapter::settle_tool(&mut tool, line, &block, output, stopped);
            events.extend(self.tool_artifacts_at(id, &tool, &status, &at));
        }
        if line["type"] != "assistant" {
            return (events, String::new());
        }
        events.extend(self.child_thinking(child, line, &at));
        let reply = root_text(&line["message"]);
        if !reply.is_empty() {
            let uuid = line["uuid"].as_str().unwrap_or_default();
            events.extend(self.conversation_message(
                child,
                uuid,
                None,
                "assistant",
                &reply,
                None,
                &at,
            ));
        }
        (events, reply)
    }

    fn end_calls(&self, calls: &mut HashMap<String, Tool>) -> Vec<Event> {
        let mut open: Vec<(String, Tool)> = calls.drain().collect();
        open.sort_by(|(a, left), (b, right)| (&left.started_at, a).cmp(&(&right.started_at, b)));
        open.iter()
            .flat_map(|(id, tool)| self.tool_artifacts(id, tool, "interrupted"))
            .collect()
    }

    /// Shows what a running fork wrote since the last look.
    pub(crate) fn show_skill(&mut self, task_id: &str) -> Vec<Event> {
        let Some(transcripts) = self.subagents.transcripts.clone() else {
            return Vec::new();
        };
        let Some(child) = self
            .subagents
            .task(task_id)
            .filter(|subagent| subagent.running())
            .map(|subagent| subagent.child.clone())
        else {
            return Vec::new();
        };
        let Some(at) = self
            .subagents
            .watched
            .skills
            .iter()
            .position(|skill| skill.task_id == task_id)
        else {
            return Vec::new();
        };
        let mut skill = self.subagents.watched.skills.remove(at);
        let mut calls = std::mem::take(&mut self.subagents.tool_calls);
        let mut events = Vec::new();
        skill.path = skill.path.or_else(|| transcripts.locate(task_id));
        while let Some((lines, drained)) = skill
            .path
            .as_ref()
            .and_then(|path| transcripts.read_lines(path, &mut skill.cursor))
        {
            for line in lines {
                let uuid = named(&line["uuid"]).unwrap_or_default();
                if !skill.shown.insert(uuid.to_owned()) {
                    continue;
                }
                let (shown, reply) = self.transcript_line(&child, None, &mut calls, &line);
                events.extend(shown);
                if !reply.is_empty() {
                    self.subagents
                        .note_reply(task_id, line["message"]["id"].as_str(), &reply);
                }
                skill.turn_ended = ends_turn(&line);
            }
            if drained {
                break;
            }
        }
        self.subagents.tool_calls = calls;
        self.subagents.watched.skills.insert(at, skill);
        events
    }

    /// How long a workflow's end waits for a member's reply: Claude Code flushes transcripts late,
    /// and the coordinator sends nothing after its end.
    pub(crate) fn workflow_flush(&self, message: &Value) -> Option<Duration> {
        if message["type"] != "system" || message["subtype"] != "task_notification" {
            return None;
        }
        let transcripts = self.subagents.transcripts.as_ref()?;
        let coordinator = self
            .subagents
            .task(message["task_id"].as_str()?)
            .filter(|subagent| subagent.running())?;
        let workflow = &coordinator.task["workflow"];
        let dir = workflow["runHandles"]["transcriptDir"].as_str()?;
        let now = now_ms();
        workflow["agents"]
            .as_array()?
            .iter()
            .filter(|agent| agent["result"].is_string())
            .filter_map(|agent| {
                let key = member_key(&coordinator.child.thread, agent["index"].as_i64()?);
                let known = self.subagents.watched.members.get(&key);
                let mut cursor = known
                    .map(|member| member.cursor.clone())
                    .unwrap_or_default();
                let mut ended =
                    known.is_some_and(|member| member.turn_ended || member.result_shown);
                let path = transcripts.member(dir, agent["agentId"].as_str()?)?;
                loop {
                    let (lines, drained) = transcripts.read_lines(&path, &mut cursor)?;
                    if let Some(last) = lines.last() {
                        ended = ends_turn(last);
                    }
                    if drained {
                        break;
                    }
                }
                let since = now - agent["completedAt"].as_i64().unwrap_or(now);
                let left = i64::try_from(FLUSH.as_millis()).unwrap_or_default() - since;
                (!ended && left > 0).then(|| Duration::from_millis(left.unsigned_abs()))
            })
            .max()
    }

    /// `projectClaudeWorkflowMembers`.
    pub(crate) fn project_members(&mut self, task_id: &str, running_only: bool) -> Vec<Event> {
        let Some(coordinator) = self.subagents.task(task_id).cloned() else {
            return Vec::new();
        };
        let Some(parent) = coordinator.child_thread.clone() else {
            return Vec::new();
        };
        let mut workflow = coordinator.task["workflow"].clone();
        let mut events = Vec::new();
        let mut enriched = false;
        for agent in workflow["agents"].as_array_mut().into_iter().flatten() {
            let index = agent["index"].as_i64().unwrap_or_default();
            let key = member_key(&coordinator.child.thread, index);
            let previous = self.subagents.watched.members.remove(&key);
            let project = Projection {
                task_id,
                coordinator_status: coordinator.task["status"].as_str().unwrap_or_default(),
                coordinator_root: &coordinator.child.root,
                transcript_dir: coordinator.task["workflow"]["runHandles"]["transcriptDir"]
                    .as_str(),
                parent: &parent,
                key: &key,
                running_only,
            };
            let (member, shown, read) = self.project_member(&project, agent, previous);
            events.extend(shown);
            let Some(member) = member else {
                continue;
            };
            if read {
                for (key, value) in [
                    ("effort", &member.metadata.effort),
                    ("speed", &member.metadata.speed),
                ] {
                    if agent.get(key).and_then(Value::as_str) != value.as_deref() {
                        enriched = true;
                        agent[key] = json!(value);
                    }
                }
            }
            self.subagents.watched.members.insert(key, member);
        }
        if enriched {
            for agent in workflow["agents"].as_array_mut().into_iter().flatten() {
                let ordered: Map<String, Value> = AGENT_FIELDS
                    .into_iter()
                    .filter_map(|key| Some((key.to_owned(), agent.get(key)?.clone())))
                    .filter(|(_, value)| !value.is_null())
                    .collect();
                *agent = Value::Object(ordered);
            }
            let mut task = coordinator.task;
            task["workflow"] = workflow;
            let thread = str_field(&task, "threadId").unwrap_or_default().to_owned();
            let node = str_field(&task, "id").unwrap_or_default().to_owned();
            events.push(self.child_event(&thread, "subagent.updated", &node, task.clone()));
            self.subagents.set_task(task_id, task);
        }
        events
    }

    /// One member: its new state, what it shows, and whether its transcript was read. `None`
    /// leaves the state as it was.
    #[allow(clippy::too_many_lines)]
    fn project_member(
        &mut self,
        project: &Projection,
        agent: &Value,
        previous: Option<Member>,
    ) -> (Option<Member>, Vec<Event>, bool) {
        let mut events = Vec::new();
        let now = now_iso();
        let own = |key: &str| str_field(agent, key).map(str::to_owned);
        let state = agent["state"].as_str().unwrap_or_default();
        let stop_at = self.subagents.running.stop_requested_at(project.task_id);
        let coordinator_runs = project.coordinator_status == "running";
        let failed_before = previous
            .as_ref()
            .is_some_and(|member| member.status == "failed");
        let status = match state {
            "queued" | "running" if !coordinator_runs => project.coordinator_status,
            "queued" => "pending",
            // Claude reports a stopped workflow's members as failed.
            "failed" if stop_at.is_some() && !failed_before => "cancelled",
            state => state,
        };
        let settled = !matches!(status, "pending" | "running");
        if project.running_only && status != "running" {
            return (previous, events, false);
        }
        let label = own("label").unwrap_or_default();
        let prompt = own("prompt").unwrap_or_else(|| label.clone());
        let model = own("model").unwrap_or_else(|| {
            str_field(&project.parent["modelSelection"], "model")
                .unwrap_or_default()
                .to_owned()
        });
        let result = own("result");
        let agent_id = own("agentId");
        let known = previous.is_some();
        let before = previous.unwrap_or_default();
        let attempt = agent["attempt"]
            .as_i64()
            .unwrap_or(if known { before.attempt } else { 1 });
        let restarted = known && attempt > before.attempt;
        let created_at = if known {
            before.created_at.clone()
        } else {
            now.clone()
        };
        let kept = |at: &Value| Some(at.clone()).filter(|at| !restarted && !at.is_null());
        let instant = |key: &str| agent[key].as_i64().map(|ms| json!(format_iso(ms)));
        let started_at = if status == "pending" {
            Value::Null
        } else {
            instant("startedAt")
                .or_else(|| kept(&before.started_at))
                .or_else(|| (status == "running").then(|| json!(now)))
                .unwrap_or(Value::Null)
        };
        let completed_at = if settled {
            instant("completedAt")
                .or_else(|| kept(&before.completed_at))
                .unwrap_or_else(|| json!(now))
        } else {
            Value::Null
        };
        let changed = !known
            || restarted
            || before.status != status
            || before.started_at != started_at
            || before.completed_at != completed_at
            || before.result != result
            || before.label != label
            || before.prompt != prompt
            || before.model != model;
        let path = project
            .transcript_dir
            .zip(agent_id.as_deref())
            .and_then(|(dir, agent)| {
                let transcripts = self.subagents.transcripts.clone()?;
                let path = transcripts.member(dir, agent)?;
                Some((transcripts, path))
            });
        let settled_read = settled
            && path.is_some()
            && if coordinator_runs {
                restarted || before.settled_reads < 3
            } else {
                restarted || !before.final_read
            };
        let live_read = status == "running" && path.is_some();
        if !changed && !settled_read && !live_read {
            return (known.then_some(before), events, false);
        }

        let node_id = ids::provider_node(DRIVER, project.key);
        let child = ChildThread {
            thread: str_field(agent, "childThreadId")
                .unwrap_or_default()
                .to_owned(),
            root: ids::provider_node(DRIVER, &format!("{}:thread-root", project.key)),
        };
        let parent_id = str_field(project.parent, "id")
            .unwrap_or_default()
            .to_owned();
        let instance = str_field(project.parent, "providerInstanceId").unwrap_or_default();
        if !known || before.label != label || before.model != model {
            let thread = super::codex_subagents::subagent_child_thread(
                project.parent,
                &child.thread,
                &node_id,
                None,
                instance,
                json!({"instanceId": instance, "model": model}),
                &label,
                &created_at,
            );
            let root = str_field(project.parent, "rootNodeId").unwrap_or(&self.ctx.root_node_id);
            events.push(self.child_event(&child.thread, "thread.created", root, thread));
        }
        if !known || before.prompt != prompt {
            events.extend(self.conversation_message(
                &child,
                &format!("{}:prompt", project.key),
                None,
                "user",
                &prompt,
                None,
                &now,
            ));
        }
        if changed {
            let node = |id: &str, thread: &str, parent: Value, root: &str, kind: &str| {
                json!({
                    "id": id,
                    "threadId": thread,
                    "runId": null,
                    "parentNodeId": parent,
                    "rootNodeId": root,
                    "kind": kind,
                    "status": status,
                    "countsForRun": false,
                    "providerThreadId": null,
                    "providerTurnId": null,
                    "nativeItemRef": native_ref(project.key),
                    "runtimeRequestId": null,
                    "checkpointScopeId": null,
                    "startedAt": started_at,
                    "completedAt": completed_at,
                })
            };
            let root = project.coordinator_root;
            let own = node(&node_id, &parent_id, json!(root), root, "subagent");
            events.push(self.child_event(&parent_id, "node.updated", &node_id, own));
            let turn = node(
                &child.root,
                &child.thread,
                Value::Null,
                &child.root,
                "root_turn",
            );
            events.push(self.child_event(&child.thread, "node.updated", &child.root, turn));
            let task = json!({
                "id": node_id,
                "threadId": parent_id,
                "runId": null,
                "parentNodeId": root,
                "origin": "provider_native",
                "createdBy": "agent",
                "driver": DRIVER,
                "providerInstanceId": instance,
                "providerThreadId": null,
                "childThreadId": child.thread,
                "nativeTaskRef": native_ref(project.key),
                "prompt": prompt,
                "title": label,
                "model": model,
                "status": status,
                "result": result,
                "startedAt": started_at,
                "completedAt": completed_at,
                "updatedAt": now,
            });
            events.push(self.child_event(&parent_id, "subagent.updated", &node_id, task));
        }

        let mut member = Member {
            status: status.to_owned(),
            attempt,
            label,
            prompt,
            model,
            created_at,
            started_at,
            completed_at,
            ..before
        };
        if restarted {
            events.extend(self.end_calls(&mut member.calls));
            member.settled_reads = 0;
            member.final_read = false;
            member.text_shown = false;
            member.turn_ended = false;
            member.result_shown = false;
        }
        if restarted || member.agent_id != agent_id {
            member.cursor = Cursor::default();
            member.metadata = Metadata::default();
        }
        member.agent_id = agent_id;
        member.result = result;
        let mut read = false;
        let mut drained = true;
        let read_at = now_ms();
        if (settled_read || live_read)
            && let Some((transcripts, path)) = path
        {
            drained = false;
            while !drained {
                let Some((lines, last)) = transcripts.read_lines(&path, &mut member.cursor) else {
                    break;
                };
                read = true;
                member.metadata.merge(&lines);
                for line in &lines {
                    let (shown, reply) =
                        self.transcript_line(&child, stop_at, &mut member.calls, line);
                    events.extend(shown);
                    member.text_shown |= !reply.is_empty();
                    member.turn_ended = ends_turn(line);
                }
                drained = last;
            }
        }
        if settled {
            // Open calls get no result once their member settled.
            events.extend(self.end_calls(&mut member.calls));
            let ended = member.completed_at.as_str().and_then(parse_iso);
            let flushed = ended.is_none_or(|ended| {
                read_at - ended >= i64::try_from(FLUSH.as_millis()).unwrap_or_default()
            });
            if !member.text_shown
                && !member.result_shown
                && let Some(result) = &member.result
                && (!read || flushed)
            {
                events.extend(self.conversation_message(
                    &child,
                    &format!("{}:result:{attempt}", project.key),
                    None,
                    "assistant",
                    &format!("Partial answer from workflow progress:\n\n{result}"),
                    None,
                    &now,
                ));
                member.result_shown = true;
            }
        }
        member.settled_reads = member.settled_reads.saturating_add(u8::from(settled_read));
        member.final_read |=
            settled_read && read && drained && member.text_shown && !coordinator_runs;
        (Some(member), events, read)
    }
}

/// The coordinator a member is shown under.
struct Projection<'a> {
    task_id: &'a str,
    coordinator_status: &'a str,
    coordinator_root: &'a str,
    transcript_dir: Option<&'a str>,
    /// The coordinator's child thread.
    parent: &'a Value,
    key: &'a str,
    running_only: bool,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_late_snapshot_never_moves_a_member_back() {
        let frame = |entries: Value| json!({"workflow_progress": entries});
        let agent = |state: &str, attempt: i64| {
            json!({"type": "workflow_agent", "index": 0, "label": "scan", "state": state,
                "startedAt": 5, "attempt": attempt, "phaseIndex": 1})
        };
        let merge = |previous: Option<&Value>, entries: Value| {
            merge_progress(previous, None, None, Some(&frame(entries)), "thread").unwrap()
        };
        let done = merge(None, json!([agent("done", 1)]));
        assert_eq!(done["agents"][0]["state"], "completed");
        let late = merge(Some(&done), json!([agent("start", 1)]));
        assert_eq!(late["agents"][0]["state"], "completed");
        let retried = merge(
            Some(&late),
            json!([{"type": "workflow_agent", "index": 0, "label": "scan",
                "state": "start", "attempt": 2}]),
        );
        assert_eq!(retried["agents"][0]["state"], "queued");
        assert_eq!(retried["agents"][0]["phaseIndex"], 1);
        assert_eq!(retried["agents"][0].get("startedAt"), None);
        assert!(merge_progress(None, None, None, Some(&json!({"usage": {}})), "thread").is_none());
    }
}
