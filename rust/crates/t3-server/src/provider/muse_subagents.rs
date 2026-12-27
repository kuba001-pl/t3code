//! Subagents and workflows Muse runs itself (`publishNativeSubagent`, `publishWorkflowAgents`,
//! `syncBackground` and the held wake in provider-muse's adapter.ts). They keep reporting after
//! the turn that started them ended, so what they need outlives that turn.

use std::collections::HashMap;

use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

use super::codex_subagents::subagent_child_thread;
use super::muse_adapter::{DRIVER, MuseTurn, PendingRequest, item_status, native_ref, text_of};
use super::notification::{Report, background_work_notification};
use crate::orchestration::delegation::subagent_thread_title;
use crate::orchestration::ids;
use crate::orchestration::sink::Event;
use crate::time::now_iso;

/// The adapter's state that outlives a turn.
#[derive(Default)]
pub struct Shared {
    /// The provider thread record as the adapter last published it.
    pub thread: Value,
    /// `pending`: live approvals and questions.
    pub pending: Vec<PendingRequest>,
    /// `observedChildren`: running subagents and workflows, with the turn that started each.
    observed: Vec<Observed>,
    /// Ended turns that still own an observed child.
    owners: Vec<MuseTurn>,
    /// `childrenByItemId`.
    children: HashMap<String, Child>,
    /// `agentEndedAt`: revisions repeat an agent's end; the first one counts.
    ended_at: HashMap<String, String>,
    /// `agentTitles`.
    titles: HashMap<String, String>,
    /// `latestSubscriptionUsage`: the last `usage/changed` report.
    pub usage: Option<Value>,
    /// `finishedBackground`: what ended while no turn of its own ran, for the next wake.
    finished: Vec<Report>,
    /// A turn Muse started by itself, held for its continuation run.
    wake: Option<Wake>,
    /// The continuation run to ask for.
    pub offer: Option<super::continuations::Offer>,
    /// Requests T3 answers for the user (full access).
    pub auto_approve: Vec<String>,
    /// The run that records the provider thread while another turn's child publishes.
    publisher: Option<(String, String)>,
}

struct Observed {
    item_id: String,
    owner: String,
    item: Value,
}

struct Child {
    session_id: String,
    thread_id: String,
    root_node_id: String,
    created_at: String,
    status: String,
    result: Option<String>,
}

/// `HeldWake`.
pub struct Wake {
    pub native_id: String,
    pub events: Vec<(String, Value)>,
    held: super::continuations::Held,
}

impl Shared {
    pub fn new(thread: Value) -> Self {
        Self {
            thread,
            ..Self::default()
        }
    }

    /// `hasPendingBackgroundWork`.
    pub fn busy(&self) -> bool {
        !self.observed.is_empty() || self.wake().is_some()
    }

    /// The wake a continuation run was asked for, unless none can start.
    pub fn wake(&self) -> Option<&Wake> {
        self.wake.as_ref().filter(|wake| !wake.held.is_refused())
    }

    pub fn wake_mut(&mut self) -> Option<&mut Wake> {
        self.wake.as_mut().filter(|wake| !wake.held.is_refused())
    }

    pub fn take_wake(&mut self) -> Option<Wake> {
        self.wake.take().filter(|wake| !wake.held.is_refused())
    }

    /// Whether the last run still records what its background work reports.
    pub fn listening(&self) -> bool {
        !self.observed.is_empty()
    }

    pub(super) fn publisher(&self) -> Option<&(String, String)> {
        self.publisher.as_ref()
    }

    fn observe(&mut self, item_id: &str, owner: &str, item: &Value) {
        let entry = Observed {
            item_id: item_id.to_owned(),
            owner: owner.to_owned(),
            item: item.clone(),
        };
        match self
            .observed
            .iter_mut()
            .find(|seen| seen.item_id == item_id)
        {
            Some(seen) => *seen = entry,
            None => self.observed.push(entry),
        }
    }

    fn pending_background_tasks(&self) -> Vec<Value> {
        self.observed
            .iter()
            .map(|seen| {
                let subagent = seen.item["kind"] == "subagent";
                let mut task = json!({
                    "taskId": background_task_id(&seen.item),
                    "kind": if subagent { "subagent" } else { "background_task" },
                });
                if let Some(description) = description(&seen.item).filter(|text| !text.is_empty()) {
                    task["description"] = json!(description);
                }
                task
            })
            .collect()
    }
}

/// `backgroundTaskId`.
fn background_task_id(item: &Value) -> &str {
    let named = |key: &str| text_of(item, key).filter(|id| !id.is_empty());
    let item_id = text_of(item, "itemId").unwrap_or_default();
    if item["kind"] == "subagent" {
        named("childSessionId")
            .or_else(|| named("subagentId"))
            .unwrap_or(item_id)
    } else {
        item_id
    }
}

fn description(item: &Value) -> Option<&str> {
    ["objective", "entryId", "fallbackText"]
        .iter()
        .find_map(|key| text_of(item, key))
}

/// `itemStatus`: a subagent whose result is ready has finished, although Muse keeps its item open.
pub(super) fn child_item_status(item: &Value) -> &'static str {
    let status = item_status(item);
    if status == "running" && item["kind"] == "subagent" && item["controlStatus"] == "resultReady" {
        "completed"
    } else {
        status
    }
}

fn settled(status: &str) -> bool {
    status != "running" && status != "pending"
}

impl MuseTurn {
    /// Takes over what the last turn left running.
    pub fn follow(&mut self, mut previous: MuseTurn) {
        let thread = std::mem::take(&mut self.shared.thread);
        self.shared = std::mem::take(&mut previous.shared);
        self.shared.thread = thread;
        self.shared.owners.push(previous);
        let observed = &self.shared.observed;
        self.shared
            .owners
            .retain(|owner| observed.iter().any(|seen| seen.owner == owner.native_id));
    }

    /// Runs `publish` on the turn that owns an observed child.
    fn on_owner(
        &mut self,
        owner: &str,
        publish: impl FnOnce(&mut MuseTurn) -> Vec<Event>,
    ) -> Vec<Event> {
        if owner == self.native_id {
            return publish(self);
        }
        let Some(at) = self
            .shared
            .owners
            .iter()
            .position(|turn| turn.native_id == owner)
        else {
            return Vec::new();
        };
        let mut turn = self.shared.owners.remove(at);
        turn.shared = std::mem::take(&mut self.shared);
        turn.shared.publisher = Some((self.ctx.run_id.clone(), self.ctx.root_node_id.clone()));
        let events = publish(&mut turn);
        self.shared = std::mem::take(&mut turn.shared);
        self.shared.publisher = None;
        if self.shared.observed.iter().any(|seen| seen.owner == owner) {
            self.shared.owners.push(turn);
        }
        events
    }

    /// An item of an ended turn's child: published by that turn, whatever runs now. `None` when
    /// the item is no such child.
    pub fn on_ended_owner_item(&mut self, item: &Value) -> Option<Vec<Event>> {
        let item_id = text_of(item, "itemId")?;
        let seen = self
            .shared
            .observed
            .iter()
            .find(|seen| seen.item_id == item_id)?;
        let running = !self.ended && seen.owner == self.native_id;
        if running || text_of(item, "turnId") != Some(seen.owner.as_str()) {
            return None;
        }
        let revision = |item: &Value| item["revision"].as_i64().unwrap_or(0);
        if revision(item) <= revision(&seen.item) {
            return Some(Vec::new());
        }
        let owner = seen.owner.clone();
        let mut events = self.on_owner(&owner, |turn| turn.publish_item(item, None));
        self.stop_recording(&mut events);
        Some(events)
    }

    /// An ended run stops recording once the last work it waited for has its own row, so a child
    /// thread that outlived it stays open until the thread's work is settled.
    fn stop_recording(&self, events: &mut Vec<Event>) {
        if !self.shared.listening()
            && let Some(row) = events
                .iter()
                .position(|event| event.kind == "turn-item.updated")
        {
            events.truncate(row + 1);
        }
    }

    /// `settleObservedChildren`: the host is gone, and its children with it.
    pub fn settle_observed(&mut self, status: &'static str) -> Vec<Event> {
        let mut events = Vec::new();
        let open: Vec<(String, Value)> = self
            .shared
            .observed
            .iter()
            .map(|seen| (seen.owner.clone(), seen.item.clone()))
            .collect();
        for (owner, item) in open {
            let mut settled = self.on_owner(&owner, |turn| turn.publish_item(&item, Some(status)));
            // A workflow's agents end with it, before the run notices.
            if item["kind"] == "subagent" && (self.ended || owner != self.native_id) {
                self.stop_recording(&mut settled);
            }
            events.extend(settled);
        }
        self.shared.observed.clear();
        if self.shared.thread["pendingBackgroundTasks"]
            .as_array()
            .is_some_and(|tasks| !tasks.is_empty())
        {
            events.push(self.sync_background());
        }
        while !self.shared.pending.is_empty() {
            events.extend(self.resolve_pending(0, "cancelled"));
        }
        events
    }

    /// `syncBackground`.
    fn sync_background(&mut self) -> Event {
        let tasks = self.shared.pending_background_tasks();
        self.update_thread(json!({"pendingBackgroundTasks": tasks}))
    }

    /// Lists a running child on the provider thread and drops one that ended.
    pub(super) fn track_child(&mut self, item: &Value, status: &str) -> Option<Event> {
        let item_id = text_of(item, "itemId").unwrap_or_default();
        let was_running = self
            .shared
            .observed
            .iter()
            .any(|seen| seen.item_id == item_id);
        let running = status == "running";
        if running {
            let owner = self.native_id.clone();
            self.shared.observe(item_id, &owner, item);
        } else if was_running {
            self.shared.observed.retain(|seen| seen.item_id != item_id);
            if self.ended {
                self.shared.finished.push(Report {
                    kind: if item["kind"] == "subagent" {
                        "subagent"
                    } else {
                        "background_task"
                    },
                    label: description(item).map(str::to_owned),
                    outcome: match status {
                        "completed" => "completed",
                        "cancelled" => "cancelled",
                        _ => "failed",
                    },
                    child_thread_id: None,
                    exit_code: None,
                });
            }
        }
        // Muse reveals a subagent's ids over several revisions, so a running child is relisted
        // whenever the id its turn item carries moves.
        let listed = self.shared.thread["pendingBackgroundTasks"]
            .as_array()
            .into_iter()
            .flatten()
            .any(|task| task["taskId"] == background_task_id(item));
        (was_running != running || (running && !listed)).then(|| self.sync_background())
    }

    /// `turn/started` for a turn T3 did not start, while none runs: its events are held for the
    /// continuation run this asks for.
    pub fn hold_wake(&mut self, native_id: &str) {
        let notification = background_work_notification(&std::mem::take(&mut self.shared.finished))
            .unwrap_or_else(|| {
                json!({"source": {"kind": "background_task"}, "outcome": "updated",
                    "summary": "Background activity updated"})
            });
        let held = super::continuations::Held::default();
        self.shared.offer = Some(held.offer(super::continuations::dispatch_command(
            &self.ctx.thread_id,
            "Background task completed.",
            notification,
            "provider",
        )));
        self.shared.wake = Some(Wake {
            native_id: native_id.to_owned(),
            events: Vec::new(),
            held,
        });
    }

    /// An event of this run on a child thread.
    fn child_event(
        &self,
        thread_id: &str,
        kind: &'static str,
        node_id: &str,
        payload: Value,
    ) -> Event {
        Event::new(thread_id, kind, &now_iso(), payload)
            .run(Some(&self.ctx.run_id))
            .node(Some(node_id))
            .driver(Some(DRIVER))
            .instance(Some(&self.ctx.instance_id))
    }

    /// `publishChildRoot`.
    fn child_root(&self, child: &Child, time: &str) -> Event {
        self.child_event(
            &child.thread_id,
            "node.updated",
            &child.root_node_id,
            json!({
                "id": child.root_node_id,
                "threadId": child.thread_id,
                "runId": null,
                "parentNodeId": null,
                "rootNodeId": child.root_node_id,
                "kind": "root_turn",
                "status": child.status,
                "countsForRun": false,
                "providerThreadId": null,
                "providerTurnId": null,
                "nativeItemRef": native_ref(&child.session_id),
                "runtimeRequestId": null,
                "checkpointScopeId": null,
                "startedAt": child.created_at,
                "completedAt": if settled(&child.status) { json!(time) } else { Value::Null },
            }),
        )
    }

    /// `publishChildMessage`: the child's prompt (first) or its result (second).
    fn child_message(&self, child: &Child, prompt: bool, text: &str, time: &str) -> Vec<Event> {
        let identity = format!(
            "{}:child:{}:{}",
            self.ctx.instance_id,
            child.session_id,
            if prompt { "prompt" } else { "result" }
        );
        let message_id = ids::provider_message(DRIVER, &identity);
        let mut message = json!({
            "createdBy": "agent",
            "creationSource": "provider",
            "id": message_id,
            "threadId": child.thread_id,
            "runId": null,
            "nodeId": child.root_node_id,
            "role": if prompt { "user" } else { "assistant" },
            "text": text,
            "attachments": [],
            "streaming": false,
            "createdAt": time,
            "updatedAt": time,
        });
        let mut item = json!({
            "id": ids::provider_turn_item(DRIVER, &identity),
            "threadId": child.thread_id,
            "runId": null,
            "nodeId": child.root_node_id,
            "providerThreadId": null,
            "providerTurnId": null,
            "nativeItemRef": native_ref(&child.session_id),
            "parentItemId": null,
            "ordinal": if prompt { 1 } else { 2 },
            "status": "completed",
            "title": null,
            "startedAt": time,
            "completedAt": time,
            "updatedAt": time,
            "messageId": message_id,
            "text": text,
        });
        if prompt {
            message["senderThreadId"] = json!(self.ctx.thread_id);
            item["createdBy"] = json!("agent");
            item["creationSource"] = json!("provider");
            item["type"] = json!("user_message");
            item["senderThreadId"] = json!(self.ctx.thread_id);
            item["inputIntent"] = json!("turn_start");
            item["attachments"] = json!([]);
        } else {
            item["type"] = json!("assistant_message");
            item["streaming"] = json!(false);
        }
        vec![
            self.child_event(
                &child.thread_id,
                "message.updated",
                &child.root_node_id,
                message,
            ),
            self.child_event(
                &child.thread_id,
                "turn-item.updated",
                &child.root_node_id,
                item,
            ),
        ]
    }

    /// `ensureChildContext`: the child thread, once Muse names the child's session.
    fn ensure_child(
        &mut self,
        item: &Value,
        parent_node_id: &str,
        title: &str,
        prompt: &str,
        status: &str,
        time: &str,
    ) -> Vec<Event> {
        let item_id = text_of(item, "itemId").unwrap_or_default();
        let Some(session_id) = text_of(item, "childSessionId").filter(|id| !id.is_empty()) else {
            return Vec::new();
        };
        if self.shared.children.contains_key(item_id) {
            return Vec::new();
        }
        let scope = format!(
            "thread:provider:{DRIVER}:provider-instance:{}:native-thread:{}",
            ids::enc(&self.ctx.instance_id),
            ids::enc(session_id)
        );
        let digest: String = Sha256::digest(scope.as_bytes())
            .iter()
            .take(8)
            .map(|byte| format!("{byte:02x}"))
            .collect();
        let child = Child {
            session_id: session_id.to_owned(),
            thread_id: format!("thread:subagent:{digest}"),
            root_node_id: ids::provider_node(
                DRIVER,
                &format!("{}:child:{session_id}:thread-root", self.ctx.instance_id),
            ),
            created_at: time.to_owned(),
            status: status.to_owned(),
            result: None,
        };
        let thread = subagent_child_thread(
            &self.ctx.app_thread,
            &child.thread_id,
            parent_node_id,
            None,
            &self.ctx.instance_id,
            self.ctx.model_selection.clone(),
            title,
            time,
        );
        let mut events = vec![
            self.child_event(
                &child.thread_id,
                "thread.created",
                &self.ctx.root_node_id,
                thread,
            ),
            self.child_root(&child, time),
        ];
        if !prompt.is_empty() {
            events.extend(self.child_message(&child, true, prompt, time));
        }
        self.shared.children.insert(item_id.to_owned(), child);
        events
    }

    /// The subagent record, its node and its row (`subagent.updated`, `node.updated`,
    /// `turn_item.updated`).
    fn agent_events(&mut self, base: Map<String, Value>, agent: &Agent<'_>) -> Vec<Event> {
        let node_id = base["nodeId"].as_str().unwrap_or_default().to_owned();
        let task_ref = native_ref(agent.task_id);
        let subagent = json!({
            "id": node_id,
            "threadId": self.ctx.thread_id,
            "runId": self.ctx.run_id,
            "parentNodeId": agent.parent_node_id,
            "origin": "provider_native",
            "createdBy": "agent",
            "driver": DRIVER,
            "providerInstanceId": self.ctx.instance_id,
            "providerThreadId": self.ctx.provider_thread_id,
            "childThreadId": agent.child_thread_id,
            "nativeTaskRef": task_ref,
            "prompt": agent.prompt,
            "title": agent.title,
            "model": null,
            "status": agent.status,
            "result": agent.result,
            "startedAt": base["startedAt"],
            "completedAt": agent.completed_at,
            "updatedAt": base["updatedAt"],
        });
        let node = json!({
            "id": node_id,
            "threadId": self.ctx.thread_id,
            "runId": self.ctx.run_id,
            "parentNodeId": agent.parent_node_id,
            "rootNodeId": self.ctx.root_node_id,
            "kind": "subagent",
            "status": agent.status,
            "countsForRun": false,
            "providerThreadId": self.ctx.provider_thread_id,
            "providerTurnId": self.provider_turn_id(),
            "nativeItemRef": task_ref,
            "runtimeRequestId": null,
            "checkpointScopeId": null,
            "startedAt": base["startedAt"],
            "completedAt": agent.completed_at,
        });
        let mut item = Value::Object(base);
        item["nativeItemRef"] = task_ref;
        if let Some(parent) = agent.parent_item_id {
            item["parentItemId"] = json!(parent);
        }
        item["type"] = json!("subagent");
        item["status"] = json!(agent.status);
        item["title"] = json!(agent.title);
        item["completedAt"] = json!(agent.completed_at);
        item["subagentId"] = json!(node_id);
        item["origin"] = json!("provider_native");
        item["driver"] = json!(DRIVER);
        item["providerInstanceId"] = json!(self.ctx.instance_id);
        item["childThreadId"] = json!(agent.child_thread_id);
        item["prompt"] = json!(agent.prompt);
        item["result"] = json!(agent.result);
        let mut events = vec![self.event("subagent.updated", Some(&node_id), subagent)];
        events.extend(self.node_event(node));
        events.push(self.event("turn-item.updated", Some(&node_id), item));
        events
    }

    /// `publishNativeSubagent`.
    pub(super) fn publish_subagent(
        &mut self,
        item: &Value,
        status: &str,
        time: &str,
    ) -> Vec<Event> {
        let item_id = text_of(item, "itemId").unwrap_or_default();
        let base = self.base_item(item_id, time);
        let prompt = text_of(item, "objective")
            .or_else(|| text_of(item, "fallbackText"))
            .unwrap_or_default();
        let ended = settled(status);
        let key = format!("subagent:{item_id}");
        let completed_at = if ended {
            Some(
                self.shared
                    .ended_at
                    .entry(key.clone())
                    .or_insert_with(|| time.to_owned())
                    .clone(),
            )
        } else {
            self.shared.ended_at.remove(&key);
            None
        };
        let ordinal = self.shared.children.len() as i64 + 1;
        let parent_title = text_of(&self.ctx.app_thread, "title").unwrap_or_default();
        let title = self
            .shared
            .titles
            .entry(key)
            .or_insert_with(|| {
                subagent_thread_title(parent_title, text_of(item, "role"), prompt, ordinal)
            })
            .clone();
        let node_id = base["nodeId"].as_str().unwrap_or_default().to_owned();
        let mut events = self.ensure_child(item, &node_id, &title, prompt, status, time);
        let result = text_of(&item["result"], "text")
            .or_else(|| text_of(&item["result"], "summary"))
            .or_else(|| {
                (status == "failed")
                    .then(|| text_of(item, "failureReason"))
                    .flatten()
            });
        let root_node_id = self.ctx.root_node_id.clone();
        let child_thread_id = self
            .shared
            .children
            .get(item_id)
            .map(|child| child.thread_id.clone());
        events.extend(self.agent_events(
            base,
            &Agent {
                parent_node_id: &root_node_id,
                parent_item_id: None,
                child_thread_id: child_thread_id.as_deref(),
                task_id: background_task_id(item),
                prompt,
                title: &title,
                status,
                result,
                completed_at: completed_at.as_deref(),
            },
        ));
        if let Some(mut child) = self.shared.children.remove(item_id) {
            if child.status != status {
                child.status = status.to_owned();
                events.push(self.child_root(&child, time));
            }
            if let Some(result) = result.filter(|result| {
                ended && !result.trim().is_empty() && child.result.as_deref() != Some(result)
            }) {
                child.result = Some(result.to_owned());
                events.extend(self.child_message(&child, false, result, time));
            }
            self.shared.children.insert(item_id.to_owned(), child);
        }
        events
    }

    /// `publishWorkflowAgents`: each child of a workflow, under the workflow's own row.
    pub(super) fn publish_workflow_agents(
        &mut self,
        item: &Value,
        workflow: &Map<String, Value>,
        workflow_status: &str,
    ) -> Vec<Event> {
        let item_id = text_of(item, "itemId").unwrap_or_default();
        let mut latest: Vec<(&str, &Value)> = Vec::new();
        for child in item["children"].as_array().into_iter().flatten() {
            let Some(id) = text_of(child, "childId") else {
                continue;
            };
            match latest.iter_mut().find(|(known, _)| *known == id) {
                Some(entry) => entry.1 = child,
                None => latest.push((id, child)),
            }
        }
        let mut events = Vec::new();
        for (index, (child_id, child)) in latest.into_iter().enumerate() {
            let time = now_iso();
            let base = self.base_item(&format!("{item_id}:agent:{child_id}"), &time);
            // Muse marks a failed attempt with `failureKind`, even when its terminal is `completed`.
            let status = match text_of(child, "terminal") {
                Some("completed") if child.get("failureKind").is_none() => "completed",
                Some("cancelled") => "cancelled",
                Some(_) => "failed",
                None if workflow_status != "running" => workflow_status,
                None if child["status"] == "scheduled" => "pending",
                None => "running",
            };
            // Children are re-sent on every workflow change; keep each one's first end time.
            let key = format!("{item_id}:{child_id}:{}", child["attempt"]);
            let completed_at = settled(status).then(|| {
                self.shared
                    .ended_at
                    .entry(key.clone())
                    .or_insert_with(|| time.clone())
                    .clone()
            });
            // Later revisions drop the label; keep the last one seen.
            if let Some(label) = text_of(child, "label")
                .map(str::trim)
                .filter(|label| !label.is_empty())
            {
                self.shared.titles.insert(key.clone(), label.to_owned());
            }
            let title = self
                .shared
                .titles
                .get(&key)
                .cloned()
                .unwrap_or_else(|| format!("Agent {}", index + 1));
            events.extend(self.agent_events(
                base,
                &Agent {
                    parent_node_id: workflow["nodeId"].as_str().unwrap_or_default(),
                    parent_item_id: workflow["id"].as_str(),
                    child_thread_id: None,
                    task_id: child_id,
                    prompt: &title,
                    title: &title,
                    status,
                    result:
                        text_of(child, "failureReason").or_else(|| text_of(child, "failureKind")),
                    completed_at: completed_at.as_deref(),
                },
            ));
        }
        events
    }
}

/// What [`MuseTurn::agent_events`] shows of a subagent or workflow agent.
struct Agent<'a> {
    parent_node_id: &'a str,
    parent_item_id: Option<&'a str>,
    child_thread_id: Option<&'a str>,
    task_id: &'a str,
    prompt: &'a str,
    title: &'a str,
    status: &'a str,
    result: Option<&'a str>,
    completed_at: Option<&'a str>,
}
