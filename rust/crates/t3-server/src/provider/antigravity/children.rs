//! An Antigravity turn's subagents. ACP names only the call that starts them, so whether they are
//! at work and what they do is read from the agent's own records.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::time::Duration;

use indexmap::IndexMap;
use serde_json::{Value, json};
use tokio::time::Instant;

use super::super::acp_adapter::AcpTurn;
use super::super::acp_subagents::{Subagent, SubagentUpdate, terminal};
use super::super::acp_tools::{self, ToolState};
use super::super::failure::Failure;
use super::transcript::{self, Entry, Kind};
use super::{protocol, work};
use crate::orchestration::ids;
use crate::orchestration::native_child_work::{Batch, Request, launches};
use crate::orchestration::sink::Event;
use crate::time::{format_iso, now_iso};

const BATCH_TITLE: &str = "Antigravity subagent batch";
/// `ACP_SUBAGENT_TRANSCRIPT_POLL_MS`.
const POLLS_MS: [u64; 3] = [1000, 2000, 5000];
/// `ACP_SUBAGENT_TRAILING_DRAIN_POLL_MS`: a subagent can report idle to its parent before its
/// transcript records the closing reply.
const TRAILING_MS: [u64; 10] = [500, 1000, 1500, 2000, 2000, 3000, 4000, 5000, 5000, 6000];

/// How far a subagent's transcript was read.
#[derive(Default)]
pub(in super::super) struct Follow {
    written: HashMap<String, Kind>,
    started: HashMap<String, String>,
    /// Entries still running, which may scroll out of what is read.
    open: Vec<Entry>,
    /// The entries of the current execution, and the last kind each child wrote in it.
    execution: HashSet<String>,
    last_is_reply: HashMap<String, bool>,
    next: Option<Instant>,
    step: usize,
    trailing: bool,
}

impl Follow {
    fn start(&mut self) {
        if self.next.is_none() || self.trailing {
            self.trailing = false;
            self.step = 0;
            self.next = Some(Instant::now());
        }
    }

    pub(in super::super) fn stop(&mut self) {
        self.trailing = false;
        self.next = None;
    }

    /// `subagentTranscriptRepliesSettled`.
    fn replied(&self) -> bool {
        !self.last_is_reply.is_empty() && self.last_is_reply.values().all(|reply| *reply)
    }
}

/// `acpSubagentStatusBlocksTurnSettlement`.
pub(in super::super) fn at_work(subagent: &Subagent) -> bool {
    matches!(
        subagent.task["status"].as_str(),
        Some("running" | "pending")
    )
}

/// `extractAntigravitySubagentUpdate`.
pub(in super::super) fn update_of(tool: &ToolState) -> Option<SubagentUpdate> {
    if !protocol::launches_subagent(tool) {
        return None;
    }
    let launch = tool
        .data
        .get("rawInput")
        .and_then(launches::of_tool_input)
        .map(|launches| launches::describe(&launches));
    let output = protocol::subagent_output(tool);
    let (title, prompt) = match launch {
        Some(launch) => (launch.title, Some(launch.prompt)),
        None => (None, None),
    };
    let prompt = prompt
        .or_else(|| output.clone())
        .or_else(|| tool.detail.clone())
        .or_else(|| tool.title.clone())
        .unwrap_or_else(|| BATCH_TITLE.to_owned());
    let status = tool
        .status
        .filter(|status| matches!(*status, "failed" | "pending"))
        .unwrap_or("running");
    Some(SubagentUpdate {
        task_id: tool.id.clone(),
        child_session_id: protocol::swarm_child_session(tool),
        prompt,
        title: Some(title.unwrap_or_else(|| BATCH_TITLE.to_owned())),
        model: protocol::swarm_model(tool),
        status,
        result: output.filter(|_| status == "failed"),
    })
}

fn update(task_id: &str, subagent: &Subagent, status: &'static str) -> SubagentUpdate {
    let text = |key: &str| subagent.task[key].as_str().map(str::to_owned);
    SubagentUpdate {
        task_id: task_id.to_owned(),
        child_session_id: subagent.child_session_id.clone(),
        prompt: text("prompt").unwrap_or_default(),
        title: text("title"),
        model: text("model"),
        status,
        result: None,
    }
}

impl AcpTurn {
    /// Gives the turn the agent's records and the idle subagents of the turns before it, which it
    /// may find at work again.
    pub(super) fn follow_children(&mut self, profile: PathBuf, idle: IndexMap<String, Subagent>) {
        self.subagents.profile = Some(profile);
        self.subagents.idle = idle;
    }

    /// The idle subagents a later turn takes over.
    pub(super) fn take_idle_children(&mut self) -> IndexMap<String, Subagent> {
        let mut idle = std::mem::take(&mut self.subagents.idle);
        let own: Vec<String> = self
            .subagents
            .by_task
            .iter()
            .filter(|(_, subagent)| subagent.task["status"] == "idle" || subagent.follow.trailing)
            .map(|(id, _)| id.clone())
            .collect();
        for id in own {
            if let Some(subagent) = self.subagents.by_task.shift_remove(&id) {
                idle.insert(id, subagent);
            }
        }
        idle
    }

    pub(super) fn has_children_at_work(&self) -> bool {
        self.subagents.by_task.values().any(at_work)
    }

    pub(super) fn has_idle_children(&self) -> bool {
        !self.subagents.idle.is_empty()
    }

    /// Whether a subagent that ended may still write its last reply.
    pub(super) fn awaits_child_reply(&self) -> bool {
        let mut all = self.subagents.all();
        all.any(|subagent| subagent.follow.trailing)
    }

    pub(super) fn next_child_read(&self) -> Option<Instant> {
        self.subagents
            .all()
            .filter_map(|child| child.follow.next)
            .min()
    }

    fn transcript(
        &self,
        task_id: &str,
        subagent: &Subagent,
        finalize: bool,
    ) -> transcript::Transcript {
        let batch = |subagent: &Subagent| Batch {
            title: subagent.task["title"].as_str().map(str::to_owned),
            prompt: subagent.task["prompt"]
                .as_str()
                .unwrap_or_default()
                .to_owned(),
        };
        let Some(profile) = &self.subagents.profile else {
            return transcript::Transcript::default();
        };
        let siblings = self.subagents.by_task.iter().chain(&self.subagents.idle);
        let request = Request {
            root_session_id: self.ctx.native_thread_id.clone(),
            native_task_id: task_id.to_owned(),
            launch: batch(subagent),
            siblings: siblings
                .filter(|(id, _)| *id != task_id)
                .map(|(id, sibling)| (id.clone(), batch(sibling)))
                .collect(),
        };
        let session = subagent.child_session_id.as_deref();
        transcript::read(profile, &request, session, finalize)
    }

    fn child_updated(&self, subagent: &Subagent) -> Event {
        let node = subagent.task["id"].as_str().unwrap_or_default();
        self.child_event(
            &self.ctx.thread_id,
            "subagent.updated",
            node,
            subagent.task.clone(),
        )
    }

    /// `drainSubagentTranscript`: what the child wrote since the last read, and whether that was
    /// anything.
    fn drain(&self, task_id: &str, subagent: &mut Subagent, finalize: bool) -> (Vec<Event>, bool) {
        let read = self.transcript(task_id, subagent, finalize);
        let mut events = Vec::new();
        if let Some(model) = read.model
            && subagent.task["model"] != model.as_str()
        {
            subagent.task["model"] = json!(model);
            subagent.task["updatedAt"] = json!(now_iso());
            events.push(self.child_updated(subagent));
        }
        let mut changed = false;
        let mut seen = HashSet::new();
        for entry in read.entries {
            seen.insert(entry.id.clone());
            let rows = self.entry_rows(task_id, subagent, &entry);
            if !rows.is_empty() {
                changed = true;
                events.extend(rows);
                subagent.follow.execution.insert(entry.id.clone());
            }
            if subagent.follow.execution.contains(&entry.id) {
                let is_reply = matches!(entry.kind, Kind::Assistant(_));
                subagent.follow.last_is_reply.insert(entry.child, is_reply);
            }
        }
        if finalize {
            for mut entry in std::mem::take(&mut subagent.follow.open) {
                if seen.contains(&entry.id) {
                    subagent.follow.open.push(entry);
                    continue;
                }
                match &mut entry.kind {
                    Kind::Reasoning { running, .. } => *running = false,
                    Kind::Tool { call, interrupted } => {
                        call.status = Some("failed");
                        *interrupted = true;
                    }
                    _ => {}
                }
                let rows = self.entry_rows(task_id, subagent, &entry);
                changed |= !rows.is_empty();
                events.extend(rows);
            }
        }
        (events, changed)
    }

    /// `projectSubagentTranscriptEntry`; empty when the entry is already written so.
    fn entry_rows(&self, task_id: &str, subagent: &mut Subagent, entry: &Entry) -> Vec<Event> {
        if subagent.follow.written.get(&entry.id) == Some(&entry.kind) {
            return Vec::new();
        }
        subagent
            .follow
            .written
            .insert(entry.id.clone(), entry.kind.clone());
        let native_id = format!(
            "{}:{task_id}:transcript:{}",
            self.ctx.native_thread_id, entry.id
        );
        let now = now_iso();
        let at = entry.at.map_or_else(|| now.clone(), format_iso);
        let started = subagent.follow.started.entry(entry.id.clone());
        let started_at = started.or_insert_with(|| at.clone()).clone();
        let ordinal = subagent.ordinal_of(&native_id);
        subagent.follow.open.retain(|open| open.id != entry.id);
        let status = match &entry.kind {
            Kind::Reasoning { running: true, .. } => "running",
            Kind::Tool {
                interrupted: true, ..
            } => "interrupted",
            Kind::Tool { call, .. } => call.item_status(false),
            Kind::Error(_) => "failed",
            _ => "completed",
        };
        let ended = terminal(status);
        if !ended {
            subagent.follow.open.push(entry.clone());
        }
        let row = |title: Value, fields: Value| {
            let mut item = json!({
                "id": ids::provider_turn_item(&self.ctx.driver, &self.key(&native_id)),
                "threadId": subagent.child_thread_id,
                "runId": null,
                "nodeId": subagent.child_root_node_id,
                "providerThreadId": subagent.task["providerThreadId"],
                "providerTurnId": null,
                "nativeItemRef": self.native_ref(&native_id, "strong"),
                "parentItemId": null,
                "ordinal": ordinal,
                "status": status,
                "title": title,
                "startedAt": started_at,
                "completedAt": ended.then_some(&now),
                "updatedAt": now,
            });
            if let (Value::Object(item), Value::Object(fields)) = (&mut item, fields) {
                item.extend(fields);
            }
            item
        };
        let item = match &entry.kind {
            Kind::Assistant(text) => {
                subagent.messages.insert(native_id.clone(), text.clone());
                subagent.latest_text.clone_from(text);
                return self.child_message_at(
                    subagent,
                    &native_id,
                    "assistant",
                    text,
                    ordinal,
                    &at,
                );
            }
            Kind::User(text) => {
                return self.child_message_at(subagent, &native_id, "user", text, ordinal, &at);
            }
            Kind::Reasoning {
                title,
                text,
                running,
            } => row(
                json!(title),
                json!({"type": "reasoning", "text": text, "streaming": running}),
            ),
            Kind::Error(message) => {
                let failure = Failure {
                    class: Some("provider_error"),
                    message: Some(message),
                    ..Failure::default()
                }
                .build();
                row(Value::Null, json!({"type": "error", "failure": failure}))
            }
            Kind::Tool { call, .. } => {
                let mut item = row(json!(call.title), json!({}));
                match acp_tools::mcp_call(call) {
                    Some(mcp) => acp_tools::mcp_item(&mut item, call, mcp, status),
                    None => acp_tools::standard_item(&mut item, call, status, &self.ctx.cwd),
                }
                item
            }
        };
        vec![self.child_event(
            &subagent.child_thread_id,
            "turn-item.updated",
            &subagent.child_root_node_id,
            item,
        )]
    }

    /// A subagent's new status: what its transcript shows by then, and how it is read from here.
    pub(in super::super) fn follow_status(
        &mut self,
        task_id: &str,
        status: &'static str,
    ) -> Vec<Event> {
        if self.subagents.profile.is_none() {
            return Vec::new();
        }
        let taken = self.subagents.by_task.shift_remove_full(task_id);
        let Some((index, _, mut subagent)) = taken else {
            return Vec::new();
        };
        let mut events = Vec::new();
        if terminal(status) {
            subagent.follow.stop();
            events = self.drain(task_id, &mut subagent, true).0;
            if matches!(status, "idle" | "completed") && !subagent.follow.replied() {
                subagent.follow.trailing = true;
                subagent.follow.step = 0;
                subagent.follow.next = Some(Instant::now() + Duration::from_millis(TRAILING_MS[0]));
            }
        } else {
            subagent.follow.start();
        }
        let children = &mut self.subagents.by_task;
        children.shift_insert(index, task_id.to_owned(), subagent);
        events
    }

    /// Reads the transcripts that are due. The answer tells whether the parent's records may have
    /// changed too.
    pub(super) fn read_children(&mut self) -> (Vec<Event>, bool) {
        let now = Instant::now();
        let is_due = |child: &Subagent| child.follow.next.is_some_and(|next| next <= now);
        let due = |children: &IndexMap<String, Subagent>| {
            let mut due: Vec<String> = children
                .iter()
                .filter(|(_, child)| is_due(child))
                .map(|(id, _)| id.clone())
                .collect();
            due.sort();
            due
        };
        let own = due(&self.subagents.by_task)
            .into_iter()
            .map(|id| (id, true));
        let idle = due(&self.subagents.idle).into_iter().map(|id| (id, false));
        let mut events = Vec::new();
        let mut moved = false;
        for (id, is_own) in own.chain(idle).collect::<Vec<_>>() {
            let children = if is_own {
                &mut self.subagents.by_task
            } else {
                &mut self.subagents.idle
            };
            let Some((index, _, mut child)) = children.shift_remove_full(&id) else {
                continue;
            };
            let trailing = child.follow.trailing;
            let (rows, changed) = self.drain(&id, &mut child, trailing);
            events.extend(rows);
            if trailing {
                if changed && child.task["result"].is_null() && !child.latest_text.is_empty() {
                    child.task["result"] = json!(child.latest_text);
                    child.task["updatedAt"] = json!(now_iso());
                    events.push(self.child_updated(&child));
                }
                child.follow.step += 1;
                match TRAILING_MS.get(child.follow.step) {
                    Some(wait) if !child.follow.replied() => {
                        child.follow.next = Some(Instant::now() + Duration::from_millis(*wait));
                    }
                    _ => {
                        child.follow.stop();
                        // The settled subagent again: the run looks at its open work once more.
                        events.push(self.child_updated(&child));
                    }
                }
            } else {
                moved |= changed;
                let step = if changed { 0 } else { child.follow.step + 1 };
                child.follow.step = step.min(POLLS_MS.len() - 1);
                let wait = POLLS_MS[child.follow.step];
                child.follow.next = Some(Instant::now() + Duration::from_millis(wait));
            }
            let children = if is_own {
                &mut self.subagents.by_task
            } else {
                &mut self.subagents.idle
            };
            children.shift_insert(index, id, child);
        }
        (events, moved)
    }

    /// `reconcileOutlivingSubagents`: takes on children an earlier run left at work, idles those
    /// that are done and goes on with idle ones that got new work.
    pub(super) fn reconcile_children(&mut self, may_idle: bool) -> Vec<Event> {
        let Some(profile) = self.subagents.profile.clone() else {
            return Vec::new();
        };
        let session = self.ctx.native_thread_id.clone();
        let mut events = Vec::new();
        for child in work::detached_children(&profile, &session) {
            if self.subagents.by_task.contains_key(&child.task_id)
                || self.subagents.idle.contains_key(&child.task_id)
                || self.runs_session(&child.child_session_id)
            {
                continue;
            }
            let update = SubagentUpdate {
                task_id: child.task_id,
                child_session_id: Some(child.child_session_id),
                prompt: child.prompt,
                title: Some(child.title),
                model: None,
                status: "running",
                result: None,
            };
            events.extend(self.emit_subagent(update, false));
        }
        let can_idle = |id: &str, child: &Subagent| {
            may_idle
                && child.task["status"] == "running"
                && self.tool(id).is_none_or(ToolState::ended)
        };
        let running: Vec<String> = self
            .subagents
            .by_task
            .iter()
            .filter(|(id, child)| can_idle(id, child))
            .map(|(id, _)| id.clone())
            .collect();
        let own = self.subagents.by_task.iter();
        let idle: Vec<String> = own
            .chain(&self.subagents.idle)
            .filter(|(_, child)| child.task["status"] == "idle")
            .map(|(id, _)| id.clone())
            .collect();
        let candidates: Vec<(String, Option<String>)> = running
            .iter()
            .chain(&idle)
            .filter_map(|id| {
                let child = self.subagents.by_task.get(id);
                let child = child.or_else(|| self.subagents.idle.get(id))?;
                Some((id.clone(), child.child_session_id.clone()))
            })
            .collect();
        if candidates.is_empty() {
            return events;
        }
        let at_work = work::children_at_work(&profile, &session, &candidates);
        for id in running {
            if !at_work.contains(&id) {
                events.extend(self.set_child_status(&id, "idle"));
            }
        }
        for id in idle.into_iter().filter(|id| at_work.contains(id)) {
            let child = self.subagents.idle.shift_remove(&id);
            let Some(mut child) = child.or_else(|| self.subagents.by_task.shift_remove(&id)) else {
                continue;
            };
            child.task["runId"] = json!(self.ctx.run_id);
            child.task["parentNodeId"] = json!(self.ctx.root_node_id);
            child.task["status"] = json!("running");
            child.task["result"] = Value::Null;
            child.task["completedAt"] = Value::Null;
            child.latest_text.clear();
            child.follow.stop();
            child.follow.last_is_reply.clear();
            child.follow.execution.clear();
            if let Some(session) = &child.child_session_id {
                self.subagents
                    .by_session
                    .insert(session.clone(), id.clone());
            }
            self.subagents.by_task.insert(id.clone(), child);
            events.extend(self.set_child_status(&id, "running"));
        }
        events
    }

    fn set_child_status(&mut self, id: &str, status: &'static str) -> Vec<Event> {
        let update = self
            .subagents
            .by_task
            .get(id)
            .map(|child| update(id, child, status));
        update
            .map(|update| self.emit_subagent(update, false))
            .unwrap_or_default()
    }

    /// The turn ends: children still at work go on in the agent as idle ones, or end with it.
    pub(super) fn settle_children(&mut self, status: &'static str) -> Vec<Event> {
        let status = if status == "completed" {
            "idle"
        } else {
            status
        };
        let children = self.subagents.by_task.iter();
        let mut open: Vec<String> = children
            .filter(|(_, child)| at_work(child))
            .map(|(id, _)| id.clone())
            .collect();
        open.sort();
        open.iter()
            .flat_map(|id| self.set_child_status(id, status))
            .collect()
    }
}
