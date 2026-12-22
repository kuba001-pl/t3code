//! Codex native subagents (`CodexAdapterV2.ts`: `registerSubagentThread`,
//! `registerSubagentActivity`, `updateSubagentStates`, `emitSubagentTaskUpdate`,
//! `emitSubagentProviderTurnStarted`, `emitSubagentUserMessage`, `updateSubagentSelection` and
//! the subagent branch of `finalizeCodexTurn`). Each native child thread a turn spawns becomes a
//! child app thread under a `subagent` node and row on its parent; the child's turns run on that
//! thread without a run of their own.

use std::collections::{HashMap, HashSet};

use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

use super::codex_adapter::{self, CodexContext, CodexTurn};
use super::notification::{Report, background_work_notification};
use crate::orchestration::sink::Event;
use crate::orchestration::{ids, str_field};
use crate::time::now_iso;

const DRIVER: &str = "codex";

/// The run that ingests the events, which tags them (`makeDomainEvent`).
#[derive(Clone)]
pub struct Tag {
    pub run_id: String,
    pub root_node_id: String,
    pub instance_id: String,
}

impl Tag {
    fn event(&self, thread: &str, kind: &'static str, node: Option<&str>, payload: Value) -> Event {
        Event::new(thread, kind, &now_iso(), payload)
            .run(Some(&self.run_id))
            .node(Some(node.unwrap_or(&self.root_node_id)))
            .driver(Some(DRIVER))
            .instance(Some(&self.instance_id))
    }
}

/// The turn a subagent hangs off (an `ActiveCodexTurnContext` as `parentContext`).
#[derive(Clone)]
pub struct Parent {
    pub thread_id: String,
    pub run_id: Option<String>,
    pub item_parent_node_id: String,
    pub root_node_id: String,
    pub provider_turn_id: String,
    pub provider_thread_id: String,
    pub provider_session_id: String,
    pub native_thread_id: String,
    pub native_turn_id: String,
    pub instance_id: String,
    /// `projectionAppThread`.
    pub app_thread: Value,
    /// The root turn's model selection (`input.modelSelection`).
    pub model_selection: Value,
    /// The native child thread this turn runs on, when it is a subagent's.
    pub subagent: Option<String>,
}

/// `CodexSubagentThreadContext`.
pub struct Subagent {
    pub parent: Parent,
    pub provider_thread: Value,
    pub child_thread: Value,
    pub subagent_node_id: String,
    pub child_root_node_id: String,
    pub child_thread_id: String,
    pub native_turn_ids: HashSet<String>,
    pub started_at: String,
    pub turn_item_id: String,
    pub task: Value,
}

/// A child's live turn.
pub struct ChildTurn {
    pub native_thread_id: String,
    pub turn: CodexTurn,
    pub node_started_at: String,
    /// Final answers already completed (`completedFinalAnswerTextsByTurn`).
    final_texts: HashSet<String>,
    /// Registration order (`activeTurns` insertion order).
    order: u64,
}

/// What a child selection Codex reported holds (`subagentSelections`).
#[derive(Clone, PartialEq)]
struct Selection {
    model: String,
    options: Option<Vec<Value>>,
}

#[derive(Default)]
pub struct Registry {
    /// By native child thread.
    pub subagents: HashMap<String, Subagent>,
    /// Live child turns by native turn id.
    pub turns: HashMap<String, ChildTurn>,
    /// Child turns that started before their thread was registered.
    pending_turns: HashMap<String, Vec<(String, String)>>,
    next_ordinals: HashMap<String, i64>,
    selections: HashMap<String, Selection>,
    /// The live root turn by native thread, the parent a child's new turn reports to.
    roots: HashMap<String, Parent>,
    next_turn_order: u64,
}

fn native_ref(native_id: &str) -> Value {
    json!({"driver": DRIVER, "nativeId": native_id, "strength": "strong"})
}

/// `idAllocator.derive.subagentThread` for Codex: the hashed legacy id.
pub fn subagent_thread_id(native_thread_id: &str) -> String {
    let legacy = format!(
        "thread:provider:{DRIVER}:native-thread:{}",
        ids::enc(native_thread_id)
    );
    let digest = Sha256::digest(legacy.as_bytes());
    let hex: String = digest.iter().map(|byte| format!("{byte:02x}")).collect();
    format!("thread:subagent:{}", &hex[..16])
}

pub fn provider_thread_id(native_thread_id: &str) -> String {
    format!(
        "provider-thread:provider:{DRIVER}:native-thread:{}",
        ids::enc(native_thread_id)
    )
}

/// `isOrchestrationV2WorkActive`.
fn active(status: &str) -> bool {
    matches!(status, "pending" | "running" | "waiting")
}

/// `codexUserMessageText`.
fn user_message_text(content: &Value) -> String {
    content
        .as_array()
        .map(|parts| {
            parts
                .iter()
                .filter(|part| part["type"] == "text")
                .filter_map(|part| part["text"].as_str())
                .collect::<Vec<_>>()
                .join("\n")
        })
        .unwrap_or_default()
        .trim()
        .to_owned()
}

/// The Codex collab status a subagent shows (`updateSubagentStates`).
fn collab_status(status: &str) -> Option<&'static str> {
    Some(match status {
        "pendingInit" => "pending",
        "running" => "running",
        "interrupted" => "interrupted",
        "completed" => "completed",
        "errored" | "notFound" => "failed",
        "shutdown" => "cancelled",
        _ => return None,
    })
}

impl Registry {
    /// The live root turn on `native_thread_id` (`findActiveTurnByNativeThreadId`).
    pub fn set_root(&mut self, parent: Parent) {
        self.roots.insert(parent.native_thread_id.clone(), parent);
    }

    pub fn clear_root(&mut self, native_thread_id: &str, native_turn_id: &str) {
        if self
            .roots
            .get(native_thread_id)
            .is_some_and(|root| root.native_turn_id == native_turn_id)
        {
            self.roots.remove(native_thread_id);
        }
    }

    pub fn selected_model(&self, native_thread_id: &str) -> Option<String> {
        self.selections
            .get(native_thread_id)
            .map(|selection| selection.model.clone())
    }

    pub fn has_selection(&self, native_thread_id: &str) -> bool {
        self.selections.contains_key(native_thread_id)
    }

    pub fn is_child_turn(&self, native_turn_id: &str) -> bool {
        self.turns.contains_key(native_turn_id)
    }

    /// The parent a child turn gives the subagents it starts.
    pub fn parent_of_turn(&self, native_turn_id: &str) -> Option<Parent> {
        let child = self.turns.get(native_turn_id)?;
        let subagent = self.subagents.get(&child.native_thread_id)?;
        let ctx = &child.turn.ctx;
        Some(Parent {
            thread_id: ctx.thread_id.clone(),
            run_id: None,
            item_parent_node_id: ctx.root_node_id.clone(),
            root_node_id: ctx.root_node_id.clone(),
            provider_turn_id: ctx.provider_turn_id.clone(),
            provider_thread_id: ctx.provider_thread_id.clone(),
            provider_session_id: ctx.provider_session_id.clone(),
            native_thread_id: child.native_thread_id.clone(),
            native_turn_id: native_turn_id.to_owned(),
            instance_id: ctx.instance_id.clone(),
            app_thread: subagent.child_thread.clone(),
            model_selection: subagent.parent.model_selection.clone(),
            subagent: Some(child.native_thread_id.clone()),
        })
    }

    /// `approvalOwnerCodexTurn`: the subagent nearest the root that a child turn runs under.
    pub fn approval_subagent_node(&self, native_turn_id: &str) -> Option<String> {
        let mut native = self.turns.get(native_turn_id)?.native_thread_id.clone();
        loop {
            let subagent = self.subagents.get(&native)?;
            match &subagent.parent.subagent {
                Some(parent) => native = parent.clone(),
                None => return Some(subagent.subagent_node_id.clone()),
            }
        }
    }

    /// [`Self::approval_subagent_node`] with the turn that subagent hangs off.
    pub fn approval_owner(&self, native_turn_id: &str) -> Option<(String, Parent)> {
        let node = self.approval_subagent_node(native_turn_id)?;
        let subagent = self
            .subagents
            .values()
            .find(|subagent| subagent.subagent_node_id == node)?;
        Some((node, subagent.parent.clone()))
    }

    /// `updateSubagentSelection`: `effort`/`tier` are `None` when the report leaves them out.
    pub fn update_selection(
        &mut self,
        native_thread_id: &str,
        model: Option<&str>,
        effort: Option<Option<&str>>,
        tier: Option<Option<&str>>,
        tag: &Tag,
    ) -> Vec<Event> {
        let Some(model) = model.map(str::trim).filter(|model| !model.is_empty()) else {
            return Vec::new();
        };
        let previous = self
            .selections
            .get(native_thread_id)
            .and_then(|selection| selection.options.clone());
        let options = if effort.is_none() && tier.is_none() {
            previous
        } else {
            let mut options: Vec<Value> = previous
                .unwrap_or_default()
                .into_iter()
                .filter(|option| match option["id"].as_str() {
                    Some("reasoningEffort") => effort.is_none(),
                    Some("serviceTier") => tier.is_none(),
                    _ => false,
                })
                .collect();
            for (id, value) in [("reasoningEffort", effort), ("serviceTier", tier)] {
                if let Some(value) = value.flatten().map(str::trim).filter(|v| !v.is_empty()) {
                    options.push(json!({"id": id, "value": value}));
                }
            }
            Some(options)
        };
        let selection = Selection {
            model: model.to_owned(),
            options,
        };
        self.selections
            .insert(native_thread_id.to_owned(), selection.clone());
        let Some(subagent) = self.subagents.get_mut(native_thread_id) else {
            return Vec::new();
        };
        let model_selection = selection_value(&subagent.task["providerInstanceId"], &selection);
        if subagent.task["modelSelection"] == model_selection {
            return Vec::new();
        }
        subagent.task["model"] = json!(selection.model);
        subagent.task["modelSelection"] = model_selection;
        subagent.task["updatedAt"] = json!(now_iso());
        let task = subagent.task.clone();
        vec![tag.event(
            str_field(&task, "threadId").unwrap_or_default(),
            "subagent.updated",
            str_field(&task, "id"),
            task.clone(),
        )]
    }

    /// `registerSubagentThread`. Returns the events and whether the child's model is unknown
    /// (the caller then reads it from Codex).
    #[allow(clippy::too_many_arguments, clippy::too_many_lines)]
    pub fn register(
        &mut self,
        parent: &Parent,
        native_thread_id: &str,
        native_item_id: &str,
        native_tool_call_id: &str,
        prompt: &str,
        title: Option<&str>,
        model: Option<&str>,
        reasoning_effort: Option<Option<&str>>,
        ordinal: i64,
        emit_initial_prompt: bool,
        tag: &Tag,
    ) -> (Vec<Event>, bool) {
        let mut events = Vec::new();
        if model.is_some() && !self.selections.contains_key(native_thread_id) {
            events.extend(self.update_selection(
                native_thread_id,
                model,
                reasoning_effort,
                None,
                tag,
            ));
        }
        if self.subagents.contains_key(native_thread_id) {
            return (events, false);
        }
        let now = now_iso();
        let subagent_node_id = ids::provider_node(DRIVER, native_item_id);
        let child_root_node_id =
            ids::provider_node(DRIVER, &format!("{native_item_id}:thread-root"));
        let child_thread_id = subagent_thread_id(native_thread_id);
        let provider_thread = json!({
            "id": provider_thread_id(native_thread_id),
            "driver": DRIVER,
            "providerInstanceId": parent.instance_id,
            "providerSessionId": parent.provider_session_id,
            "appThreadId": child_thread_id,
            "ownerNodeId": null,
            "nativeThreadRef": native_ref(native_thread_id),
            "nativeConversationHeadRef": null,
            "status": "idle",
            "firstRunOrdinal": null,
            "lastRunOrdinal": null,
            "handoffIds": [],
            "forkedFrom": {
                "providerThreadId": parent.provider_thread_id,
                "providerTurnId": parent.provider_turn_id,
            },
            "pendingBackgroundTasks": [],
            "contextUsage": null,
            "nativeMetadata": null,
            "goal": null,
            "createdAt": now,
            "updatedAt": now,
        });
        let reported = self.selections.get(native_thread_id).cloned();
        let model = reported
            .as_ref()
            .map(|selection| selection.model.clone())
            .or_else(|| model.map(str::to_owned));
        let mut task = json!({
            "id": subagent_node_id,
            "threadId": parent.thread_id,
            "runId": parent.run_id,
            "parentNodeId": parent.item_parent_node_id,
            "origin": "provider_native",
            "createdBy": "agent",
            "driver": DRIVER,
            "providerInstanceId": parent.instance_id,
            "providerThreadId": provider_thread["id"],
            "childThreadId": child_thread_id,
            "nativeTaskRef": native_ref(native_item_id),
            "prompt": prompt,
            "title": title,
            "model": model,
            "status": "running",
            "result": null,
            "startedAt": now,
            "completedAt": null,
            "updatedAt": now,
        });
        if let Some(selection) = &reported {
            task["modelSelection"] = selection_value(&json!(parent.instance_id), selection);
        }
        // A child's effort can differ from the parent's. Until Codex reports it, show none.
        let model_selection = if task["modelSelection"].is_object() {
            task["modelSelection"].clone()
        } else {
            let input = &parent.model_selection;
            let options: Vec<Value> = input["options"]
                .as_array()
                .cloned()
                .unwrap_or_default()
                .into_iter()
                .filter(|option| option["id"] != "reasoningEffort")
                .collect();
            let mut selection = input.clone();
            selection["model"] = if task["model"].is_string() {
                task["model"].clone()
            } else {
                input["model"].clone()
            };
            selection["options"] = json!(options);
            selection
        };
        let title_text = crate::orchestration::delegation::subagent_thread_title(
            str_field(&parent.app_thread, "title").unwrap_or_default(),
            title,
            prompt,
            ordinal,
        );
        let child_thread = child_thread(
            &parent.app_thread,
            &child_thread_id,
            &subagent_node_id,
            provider_thread["id"].as_str().unwrap_or_default(),
            &parent.instance_id,
            model_selection,
            &title_text,
            &now,
        );
        let turn_item_id = ids::provider_turn_item(DRIVER, native_item_id);
        events.push(tag.event(
            &child_thread_id,
            "thread.created",
            None,
            child_thread.clone(),
        ));
        events.push(tag.event(
            &parent.thread_id,
            "node.updated",
            Some(&subagent_node_id),
            json!({
                "id": subagent_node_id,
                "threadId": parent.thread_id,
                "runId": parent.run_id,
                "parentNodeId": parent.item_parent_node_id,
                "rootNodeId": parent.root_node_id,
                "kind": "subagent",
                "status": "running",
                "countsForRun": false,
                "providerThreadId": provider_thread["id"],
                "providerTurnId": parent.provider_turn_id,
                "nativeItemRef": native_ref(native_tool_call_id),
                "runtimeRequestId": null,
                "checkpointScopeId": null,
                "startedAt": now,
                "completedAt": null,
            }),
        ));
        events.push(tag.event(
            &child_thread_id,
            "node.updated",
            Some(&child_root_node_id),
            json!({
                "id": child_root_node_id,
                "threadId": child_thread_id,
                "runId": null,
                "parentNodeId": null,
                "rootNodeId": child_root_node_id,
                "kind": "root_turn",
                "status": "running",
                "countsForRun": false,
                "providerThreadId": provider_thread["id"],
                "providerTurnId": null,
                "nativeItemRef": native_ref(native_item_id),
                "runtimeRequestId": null,
                "checkpointScopeId": null,
                "startedAt": now,
                "completedAt": null,
            }),
        ));
        events.push(tag.event(
            &child_thread_id,
            "provider-thread.updated",
            None,
            crate::orchestration::commands::canonical_provider_thread(provider_thread.clone()),
        ));
        if emit_initial_prompt && !prompt.is_empty() {
            let prompt_item = format!("{native_item_id}:prompt");
            events.extend(conversation_events(
                tag,
                &ConversationMessage {
                    sender_thread_id: &parent.thread_id,
                    native_item_id: &prompt_item,
                    thread_id: &child_thread_id,
                    root_node_id: &child_root_node_id,
                    provider_thread_id: provider_thread["id"].as_str().unwrap_or_default(),
                    provider_turn_id: None,
                    text: prompt,
                    ordinal: 100,
                    now: &now,
                },
            ));
        }
        let needs_model = task["model"].is_null();
        self.subagents.insert(
            native_thread_id.to_owned(),
            Subagent {
                parent: parent.clone(),
                provider_thread,
                child_thread,
                subagent_node_id,
                child_root_node_id,
                child_thread_id,
                native_turn_ids: HashSet::new(),
                started_at: now,
                turn_item_id,
                task,
            },
        );
        events.extend(self.task_update(native_thread_id, &TaskUpdate::status("running"), tag));
        for (turn_id, started_at) in self
            .pending_turns
            .remove(native_thread_id)
            .unwrap_or_default()
        {
            events.extend(self.turn_started(native_thread_id, &turn_id, &started_at, tag));
        }
        (events, needs_model)
    }

    pub fn seed_ordinal(&mut self, provider_thread_id: String, latest: i64) {
        let next = self.next_ordinals.entry(provider_thread_id).or_insert(0);
        *next = latest.max(*next);
    }

    /// `registerSubagentActivity` for a `subAgentActivity` item; `parent` is the turn it arrived
    /// on, absent for lifecycle reports of a known child.
    pub fn activity(
        &mut self,
        parent: Option<&Parent>,
        item: &Value,
        tag: &Tag,
    ) -> (Vec<Event>, Option<String>) {
        let Some(agent) = item["agentThreadId"].as_str() else {
            return (Vec::new(), None);
        };
        let kind = item["kind"].as_str().unwrap_or_default();
        let registered = self.subagents.contains_key(agent);
        let resumed = kind == "interacted" && !registered;
        if kind == "started" || resumed {
            let Some(parent) = parent else {
                return (Vec::new(), None);
            };
            // A child can message its root, which is never one of its subagents.
            if resumed && self.root_native_thread(&parent.native_thread_id) == agent {
                return (Vec::new(), None);
            }
            let ordinal = self
                .subagents
                .values()
                .filter(|subagent| subagent.parent.root_node_id == parent.root_node_id)
                .count() as i64
                + 1;
            let item_id = item["id"].as_str().unwrap_or_default();
            let (mut events, needs_model) = self.register(
                parent,
                agent,
                &format!("{item_id}:{agent}"),
                item_id,
                "",
                item["agentPath"].as_str(),
                None,
                None,
                ordinal,
                false,
                tag,
            );
            for event in &mut events {
                event.create_only = resumed && event.kind == "thread.created";
            }
            return (events, needs_model.then(|| agent.to_owned()));
        }
        if !registered {
            return (Vec::new(), None);
        }
        let events = match kind {
            "interrupted" | "completed" => self.task_update(agent, &TaskUpdate::status(kind), tag),
            _ => Vec::new(),
        };
        (events, None)
    }

    /// `registerSubagentThreads` for a completed `spawnAgent` call.
    pub fn spawned(
        &mut self,
        parent: &Parent,
        item: &Value,
        tag: &Tag,
    ) -> (Vec<Event>, Vec<String>) {
        let mut events = Vec::new();
        let mut unknown = Vec::new();
        if item["tool"] != "spawnAgent" {
            return (events, unknown);
        }
        let receivers: Vec<String> = item["receiverThreadIds"]
            .as_array()
            .map(|ids| {
                ids.iter()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect()
            })
            .unwrap_or_default();
        let model = item["model"].as_str().filter(|model| !model.is_empty());
        let effort = item.get("reasoningEffort").map(|effort| effort.as_str());
        let item_id = item["id"].as_str().unwrap_or_default();
        for (index, native) in receivers.iter().enumerate() {
            let (more, needs_model) = self.register(
                parent,
                native,
                &format!("{item_id}:{native}"),
                item_id,
                item["prompt"].as_str().unwrap_or_default(),
                None,
                model,
                effort,
                index as i64 + 1,
                true,
                tag,
            );
            events.extend(more);
            if needs_model {
                unknown.push(native.clone());
            }
        }
        (events, unknown)
    }

    /// `updateSubagentStates`: the statuses a collab call reports for known children.
    pub fn collab_states(&mut self, item: &Value, tag: &Tag) -> Vec<Event> {
        let mut events = Vec::new();
        let Some(states) = item["agentsStates"].as_object() else {
            return events;
        };
        for (native, state) in states {
            if !self.subagents.contains_key(native) {
                continue;
            }
            let Some(status) = state["status"].as_str().and_then(collab_status) else {
                continue;
            };
            let mut update = TaskUpdate::status(status);
            if let Some(message) = state["message"].as_str() {
                update.result = Some(Some(message.to_owned()));
            }
            events.extend(self.task_update(native, &update, tag));
        }
        events
    }

    /// Live child turns descending from the root on `root_native_thread_id`, oldest first
    /// (`interruptTurn`'s lineage targets).
    pub fn lineage_turns(&self, root_native_thread_id: &str) -> Vec<(String, String)> {
        let mut turns: Vec<(u64, String, String)> = self
            .turns
            .iter()
            .filter(|(_, child)| self.descends_from(&child.native_thread_id, root_native_thread_id))
            .map(|(turn, child)| (child.order, child.native_thread_id.clone(), turn.clone()))
            .collect();
        turns.sort();
        turns
            .into_iter()
            .map(|(_, thread, turn)| (thread, turn))
            .collect()
    }

    /// A child of the root on `root_native_thread_id` still has a live turn or an unsettled task.
    pub fn lineage_active(&self, root_native_thread_id: &str) -> bool {
        !self.lineage_turns(root_native_thread_id).is_empty()
            || self.subagents.iter().any(|(native, subagent)| {
                active(str_field(&subagent.task, "status").unwrap_or_default())
                    && self.descends_from(native, root_native_thread_id)
            })
    }

    /// A subagent still runs, under the root on `root_native_thread_id` or anywhere.
    pub fn has_running(&self, root_native_thread_id: Option<&str>) -> bool {
        self.subagents.iter().any(|(native, subagent)| {
            str_field(&subagent.task, "status") == Some("running")
                && root_native_thread_id.is_none_or(|root| self.descends_from(native, root))
        })
    }

    /// Whether `ancestor` spawned `native_thread_id`, directly or through other subagents
    /// (`isSubagentOfProviderThread`).
    fn descends_from(&self, native_thread_id: &str, ancestor: &str) -> bool {
        let mut native = native_thread_id;
        while let Some(subagent) = self.subagents.get(native) {
            native = &subagent.parent.native_thread_id;
            if native == ancestor {
                return true;
            }
        }
        false
    }

    /// The root native thread a native thread belongs to.
    pub fn root_native_thread(&self, native_thread_id: &str) -> String {
        let mut native = native_thread_id.to_owned();
        while let Some(parent) = self
            .subagents
            .get(&native)
            .map(|s| s.parent.native_thread_id.clone())
        {
            native = parent;
        }
        native
    }

    /// `emitSubagentTaskUpdate`.
    pub fn task_update(
        &mut self,
        native_thread_id: &str,
        input: &TaskUpdate,
        tag: &Tag,
    ) -> Vec<Event> {
        let Some(subagent) = self.subagents.get_mut(native_thread_id) else {
            return Vec::new();
        };
        let now = now_iso();
        let mut prior = subagent.task.clone();
        if input.reopen
            && let Value::Object(fields) = &mut prior
        {
            fields.remove("progress");
        }
        let settled = !active(str_field(&prior, "status").unwrap_or_default());
        // Late snapshots must not reopen completed children; only new turns may.
        if settled && active(&input.status) && !input.reopen {
            return Vec::new();
        }
        let status = if settled && !input.reopen {
            str_field(&prior, "status").unwrap_or_default().to_owned()
        } else {
            input.status.clone()
        };
        let completed_at = if active(&status) {
            Value::Null
        } else if !prior["completedAt"].is_null() {
            prior["completedAt"].clone()
        } else {
            input
                .completed_at
                .clone()
                .map_or_else(|| json!(now), Value::from)
        };
        let mut task = prior;
        task["status"] = json!(status);
        if input.reopen {
            task["runId"] = json!(subagent.parent.run_id);
            task["parentNodeId"] = json!(subagent.parent.item_parent_node_id);
        }
        if let Some(started_at) = &input.started_at {
            task["startedAt"] = json!(started_at);
            subagent.started_at = started_at.clone();
        }
        if let Some(progress) = &input.progress {
            task["progress"] = json!(progress);
        }
        if let Some(result) = &input.result {
            task["result"] = json!(result);
        }
        task["completedAt"] = completed_at;
        task["updatedAt"] = json!(now);
        let task = crate::orchestration::delegation::canonical_subagent(task);
        subagent.task = task.clone();
        // A later run's agent naming a child an earlier run settled is that run's news
        // (`routeProviderEvent`), and nothing reads it any more.
        if settled && !input.reopen && task["runId"].as_str().is_some_and(|run| run != tag.run_id) {
            return Vec::new();
        }
        let mut item = json!({
            "id": subagent.turn_item_id,
            "threadId": task["threadId"],
            "runId": task["runId"],
            "nodeId": task["id"],
            "providerThreadId": task["providerThreadId"],
            "providerTurnId": subagent.parent.provider_turn_id,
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
        let thread = str_field(&task, "threadId").unwrap_or_default().to_owned();
        let node = str_field(&task, "id").map(str::to_owned);
        vec![
            tag.event(&thread, "subagent.updated", node.as_deref(), task),
            tag.event(&thread, "turn-item.updated", node.as_deref(), item),
        ]
    }

    /// `rememberSubagentTurnStarted`.
    pub fn child_turn_started(
        &mut self,
        native_thread_id: &str,
        native_turn_id: &str,
        started_at: &str,
        tag: &Tag,
    ) -> Vec<Event> {
        if self.subagents.contains_key(native_thread_id) {
            return self.turn_started(native_thread_id, native_turn_id, started_at, tag);
        }
        self.pending_turns
            .entry(native_thread_id.to_owned())
            .or_default()
            .push((native_turn_id.to_owned(), started_at.to_owned()));
        Vec::new()
    }

    /// `emitSubagentProviderTurnStarted`.
    fn turn_started(
        &mut self,
        native_thread_id: &str,
        native_turn_id: &str,
        started_at: &str,
        tag: &Tag,
    ) -> Vec<Event> {
        let parent_native = match self.subagents.get(native_thread_id) {
            Some(subagent) if !subagent.native_turn_ids.contains(native_turn_id) => {
                subagent.parent.native_thread_id.clone()
            }
            _ => return Vec::new(),
        };
        let current_parent = self.roots.get(&parent_native).cloned().or_else(|| {
            let turn = self
                .turns
                .iter()
                .find(|(_, turn)| turn.native_thread_id == parent_native)
                .map(|(id, _)| id.clone())?;
            self.parent_of_turn(&turn)
        });
        let Some(subagent) = self.subagents.get_mut(native_thread_id) else {
            return Vec::new();
        };
        subagent.native_turn_ids.insert(native_turn_id.to_owned());
        if let Some(parent) = current_parent {
            subagent.parent = parent;
        }
        let provider_thread_id = str_field(&subagent.provider_thread, "id")
            .unwrap_or_default()
            .to_owned();
        let ordinal = {
            let next = self
                .next_ordinals
                .get(&provider_thread_id)
                .map_or(1, |previous| (previous + 1).max(1));
            self.next_ordinals.insert(provider_thread_id.clone(), next);
            next
        };
        let subagent = self.subagents.get(native_thread_id).expect("registered");
        let provider_node_id = if ordinal == 1 {
            subagent.child_root_node_id.clone()
        } else {
            ids::provider_node(DRIVER, &format!("{native_turn_id}:thread-root"))
        };
        let mut turn = CodexTurn::new(CodexContext {
            thread_id: subagent.child_thread_id.clone(),
            run_id: tag.run_id.clone(),
            root_node_id: provider_node_id.clone(),
            provider_thread_id: provider_thread_id.clone(),
            provider_turn_id: codex_adapter::provider_turn_id(native_turn_id),
            provider_session_id: str_field(&subagent.provider_thread, "providerSessionId")
                .unwrap_or_default()
                .to_owned(),
            instance_id: tag.instance_id.clone(),
            attempt_id: String::new(),
            native_turn_id: native_turn_id.to_owned(),
            provider_turn_ordinal: ordinal,
            model: String::new(),
            child: true,
        });
        turn.turn_started_at = started_at.to_owned();
        let child_thread_id = subagent.child_thread_id.clone();
        let native_task_ref = subagent.task["nativeTaskRef"].clone();
        let mut provider_thread = subagent.provider_thread.clone();
        provider_thread["status"] = json!("active");
        provider_thread["updatedAt"] = json!(now_iso());
        let mut update = TaskUpdate::status("running");
        update.started_at = Some(started_at.to_owned());
        if ordinal > 1 {
            update.reopen = true;
            update.result = Some(None);
        }
        let mut events = self.task_update(native_thread_id, &update, tag);
        events.push(tag.event(
            &child_thread_id,
            "provider-thread.updated",
            None,
            crate::orchestration::commands::canonical_provider_thread(provider_thread),
        ));
        events.push(tag.event(
            &child_thread_id,
            "provider-turn.updated",
            Some(&provider_node_id),
            turn.provider_turn(),
        ));
        events.push(tag.event(
            &child_thread_id,
            "node.updated",
            Some(&provider_node_id),
            json!({
                "id": provider_node_id,
                "threadId": child_thread_id,
                "runId": null,
                "parentNodeId": null,
                "rootNodeId": provider_node_id,
                "kind": "root_turn",
                "status": "running",
                "countsForRun": false,
                "providerThreadId": provider_thread_id,
                "providerTurnId": turn.ctx.provider_turn_id,
                "nativeItemRef": native_task_ref,
                "runtimeRequestId": null,
                "checkpointScopeId": null,
                "startedAt": started_at,
                "completedAt": null,
            }),
        ));
        self.next_turn_order += 1;
        self.turns.insert(
            native_turn_id.to_owned(),
            ChildTurn {
                native_thread_id: native_thread_id.to_owned(),
                turn,
                node_started_at: started_at.to_owned(),
                final_texts: HashSet::new(),
                order: self.next_turn_order,
            },
        );
        events
    }

    /// A child turn's item notification; the caller handles nested subagent items first.
    pub fn child_notification(&mut self, method: &str, params: &Value, tag: &Tag) -> Vec<Event> {
        let Some(turn_id) = params["turnId"].as_str() else {
            return Vec::new();
        };
        let Some(child) = self.turns.get_mut(turn_id) else {
            return Vec::new();
        };
        let native_thread_id = child.native_thread_id.clone();
        let item = &params["item"];
        let mut events = Vec::new();
        let mut progress = None;
        let mut final_answer = None;
        match (method, item["type"].as_str()) {
            ("item/started" | "item/completed", Some("userMessage")) => {
                if child.turn.ctx.provider_turn_ordinal > 1 {
                    let text = user_message_text(&item["content"]);
                    if !text.is_empty() {
                        let ctx = child.turn.ctx.clone();
                        let native_item = item["id"].as_str().unwrap_or_default().to_owned();
                        let sender = self
                            .subagents
                            .get(&native_thread_id)
                            .map(|s| s.parent.thread_id.clone())
                            .unwrap_or_default();
                        let now = now_iso();
                        events.extend(conversation_events(
                            tag,
                            &ConversationMessage {
                                sender_thread_id: &sender,
                                native_item_id: &native_item,
                                thread_id: &ctx.thread_id,
                                root_node_id: &ctx.root_node_id,
                                provider_thread_id: &ctx.provider_thread_id,
                                provider_turn_id: Some(&ctx.provider_turn_id),
                                text: &text,
                                ordinal: 0,
                                now: &now,
                            },
                        ));
                    }
                }
                return events;
            }
            ("item/started", Some("commandExecution")) => {
                progress = item["command"].as_str().map(str::to_owned);
            }
            ("item/completed", Some("agentMessage")) => {
                let phase = item["phase"].as_str();
                if phase.is_none() || phase == Some("final_answer") {
                    let text = item["text"].as_str().unwrap_or_default().to_owned();
                    let emitted = child.final_texts.is_empty()
                        || (!text.is_empty()
                            && (phase != Some("final_answer")
                                || !child.final_texts.contains(&text)));
                    child.final_texts.insert(text.clone());
                    if emitted {
                        final_answer = Some(text);
                    }
                }
            }
            _ => {}
        }
        events.extend(child.turn.on_notification(method, params));
        if let Some(text) = final_answer {
            let status = self
                .subagents
                .get(&native_thread_id)
                .and_then(|s| str_field(&s.task, "status").map(str::to_owned))
                .unwrap_or_default();
            let mut update = TaskUpdate::status_owned(status);
            update.result = Some(Some(text));
            events.extend(self.task_update(&native_thread_id, &update, tag));
        }
        if let Some(line) = progress
            .map(|line| line.trim().to_owned())
            .filter(|l| !l.is_empty())
        {
            let current = self.subagents.get(&native_thread_id).map(|s| {
                (
                    str_field(&s.task, "status").unwrap_or_default().to_owned(),
                    s.task.get("progress").cloned(),
                )
            });
            if let Some((status, current)) = current
                && active(&status)
                && current != Some(json!(line))
            {
                let mut update = TaskUpdate::status_owned(status);
                update.progress = Some(line);
                events.extend(self.task_update(&native_thread_id, &update, tag));
            }
        }
        events
    }

    /// The subagent branch of `finalizeCodexTurn` for a finished child turn.
    pub fn child_turn_completed(
        &mut self,
        native_turn_id: &str,
        status: &str,
        completed_at: &str,
        turn_token_usage: Value,
        executed_model: Option<String>,
        tag: &Tag,
    ) -> Vec<Event> {
        let Some(mut child) = self.turns.remove(native_turn_id) else {
            return Vec::new();
        };
        child.turn.turn_token_usage = turn_token_usage;
        child.turn.executed_model = executed_model;
        let mut events = child.turn.finish(status, completed_at);
        let Some(subagent) = self.subagents.get(&child.native_thread_id) else {
            return events;
        };
        let ctx = &child.turn.ctx;
        events.push(tag.event(
            &ctx.thread_id,
            "node.updated",
            Some(&ctx.root_node_id),
            json!({
                "id": ctx.root_node_id,
                "threadId": ctx.thread_id,
                "runId": null,
                "parentNodeId": null,
                "rootNodeId": ctx.root_node_id,
                "kind": "root_turn",
                "status": status,
                "countsForRun": false,
                "providerThreadId": ctx.provider_thread_id,
                "providerTurnId": ctx.provider_turn_id,
                "nativeItemRef": subagent.task["nativeTaskRef"],
                "runtimeRequestId": null,
                "checkpointScopeId": null,
                "startedAt": child.node_started_at,
                "completedAt": completed_at,
            }),
        ));
        let mut provider_thread = subagent.provider_thread.clone();
        provider_thread["status"] = json!("idle");
        provider_thread["updatedAt"] = json!(completed_at);
        events.push(tag.event(
            &ctx.thread_id,
            "provider-thread.updated",
            None,
            crate::orchestration::commands::canonical_provider_thread(provider_thread),
        ));
        let parent = &subagent.parent;
        events.push(tag.event(
            &parent.thread_id,
            "node.updated",
            Some(&subagent.subagent_node_id),
            json!({
                "id": subagent.subagent_node_id,
                "threadId": parent.thread_id,
                "runId": parent.run_id,
                "parentNodeId": parent.item_parent_node_id,
                "rootNodeId": parent.root_node_id,
                "kind": "subagent",
                "status": status,
                "countsForRun": false,
                "providerThreadId": ctx.provider_thread_id,
                "providerTurnId": parent.provider_turn_id,
                "nativeItemRef": subagent.task["nativeTaskRef"],
                "runtimeRequestId": null,
                "checkpointScopeId": null,
                "startedAt": subagent.started_at,
                "completedAt": completed_at,
            }),
        ));
        let mut update = TaskUpdate::status_owned(status.to_owned());
        update.completed_at = Some(completed_at.to_owned());
        events.extend(self.task_update(&child.native_thread_id, &update, tag));
        events
    }

    /// Codex does not wake a completed parent turn, leaving child results unread, so a direct
    /// child that finishes after its root turn completed asks for a run of its own; grandchildren
    /// report to their own parent.
    pub fn completion_wake(&self, native_thread_id: &str) -> Option<Value> {
        let subagent = self.subagents.get(native_thread_id)?;
        if subagent.parent.subagent.is_some() {
            return None;
        }
        let task = &subagent.task;
        let outcome = match str_field(task, "status") {
            Some("completed") => "completed",
            Some("failed") => "failed",
            _ => return None,
        };
        let label = [str_field(task, "title"), str_field(task, "prompt")]
            .into_iter()
            .flatten()
            .map(str::trim)
            .find(|text| !text.is_empty())
            .map(str::to_owned);
        let header = format!(
            "Subagent {outcome}: {}",
            label
                .clone()
                .unwrap_or_else(|| str_field(task, "id").unwrap_or_default().to_owned())
        );
        let detail = match str_field(task, "result").filter(|result| !result.is_empty()) {
            Some(result) => format!("{header}\n\nResult:\n{result}"),
            None => header,
        };
        let notification = background_work_notification(&[Report {
            kind: "subagent",
            label,
            outcome,
            child_thread_id: Some(subagent.child_thread_id.clone()),
            exit_code: None,
        }])?;
        Some(super::continuations::dispatch_command(
            &subagent.parent.thread_id,
            &detail,
            notification,
            "server",
        ))
    }

    /// Child turns with deltas to write.
    pub fn has_dirty_text(&self) -> bool {
        self.turns.values().any(|child| child.turn.has_dirty_text())
    }

    pub fn flush_text(&mut self) -> Vec<Event> {
        self.turns
            .values_mut()
            .flat_map(|child| child.turn.flush_text())
            .collect()
    }
}

/// What `emitSubagentTaskUpdate` changes.
pub struct TaskUpdate {
    status: String,
    pub result: Option<Option<String>>,
    pub completed_at: Option<String>,
    pub started_at: Option<String>,
    pub reopen: bool,
    pub progress: Option<String>,
}

impl TaskUpdate {
    fn status(status: &str) -> Self {
        Self::status_owned(status.to_owned())
    }

    fn status_owned(status: String) -> Self {
        Self {
            status,
            result: None,
            completed_at: None,
            started_at: None,
            reopen: false,
            progress: None,
        }
    }
}

fn selection_value(instance: &Value, selection: &Selection) -> Value {
    let mut value = Map::new();
    value.insert("instanceId".into(), instance.clone());
    value.insert("model".into(), json!(selection.model));
    if let Some(options) = &selection.options {
        value.insert("options".into(), json!(options));
    }
    Value::Object(value)
}

/// `makeSubagentChildThread` for a provider-created child.
#[allow(clippy::too_many_arguments)]
fn child_thread(
    parent: &Value,
    child_id: &str,
    parent_node_id: &str,
    provider_thread_id: &str,
    instance_id: &str,
    model_selection: Value,
    title: &str,
    now: &str,
) -> Value {
    subagent_child_thread(
        parent,
        child_id,
        parent_node_id,
        Some(provider_thread_id),
        instance_id,
        model_selection,
        title,
        now,
    )
}

/// `makeSubagentChildThread`, shared by every provider with native subagents.
#[allow(clippy::too_many_arguments)]
pub(crate) fn subagent_child_thread(
    parent: &Value,
    child_id: &str,
    parent_node_id: &str,
    provider_thread_id: Option<&str>,
    instance_id: &str,
    model_selection: Value,
    title: &str,
    now: &str,
) -> Value {
    let mut child = parent.clone();
    if let Value::Object(fields) = &mut child {
        fields.remove("delegatedFrom");
        fields.remove("handoff");
        fields.remove("historyOrigin");
    }
    for (key, value) in [
        ("createdBy", json!("agent")),
        ("creationSource", json!("provider")),
        ("id", json!(child_id)),
        ("title", json!(title)),
        ("titleRegeneration", Value::Null),
        ("titleRenamed", json!(false)),
        ("linkedPullRequest", Value::Null),
        ("pullRequests", json!([])),
        ("providerInstanceId", json!(instance_id)),
        ("modelSelection", model_selection),
        ("activeProviderThreadId", json!(provider_thread_id)),
        (
            "lineage",
            json!({
                "parentThreadId": parent["id"],
                "relationshipToParent": "subagent",
                "rootThreadId": parent["lineage"]["rootThreadId"],
            }),
        ),
        (
            "forkedFrom",
            json!({"type": "node", "nodeId": parent_node_id}),
        ),
        ("createdAt", json!(now)),
        ("updatedAt", json!(now)),
        ("archivedAt", Value::Null),
        ("settledOverride", Value::Null),
        ("settledAt", Value::Null),
        ("snoozedUntil", Value::Null),
        ("snoozedAt", Value::Null),
        ("pinnedAt", Value::Null),
        ("pinOrderKey", Value::Null),
        ("autoSettleDisabledAt", Value::Null),
        ("guestShare", Value::Null),
        ("lastVisitedAt", Value::Null),
        ("deletedAt", Value::Null),
    ] {
        child[key] = value;
    }
    crate::orchestration::mutations::canonical_thread(child)
}

struct ConversationMessage<'a> {
    sender_thread_id: &'a str,
    native_item_id: &'a str,
    thread_id: &'a str,
    root_node_id: &'a str,
    provider_thread_id: &'a str,
    provider_turn_id: Option<&'a str>,
    text: &'a str,
    ordinal: i64,
    now: &'a str,
}

/// `makeSubagentConversationArtifacts` for a user message on a child thread.
fn conversation_events(tag: &Tag, input: &ConversationMessage<'_>) -> Vec<Event> {
    let message_id = ids::provider_message(DRIVER, input.native_item_id);
    let message = json!({
        "createdBy": "agent",
        "creationSource": "provider",
        "id": message_id,
        "threadId": input.thread_id,
        "runId": null,
        "nodeId": input.root_node_id,
        "role": "user",
        "senderThreadId": input.sender_thread_id,
        "text": input.text,
        "attachments": [],
        "streaming": false,
        "createdAt": input.now,
        "updatedAt": input.now,
    });
    let item = json!({
        "id": ids::provider_turn_item(DRIVER, input.native_item_id),
        "threadId": input.thread_id,
        "runId": null,
        "nodeId": input.root_node_id,
        "providerThreadId": input.provider_thread_id,
        "providerTurnId": input.provider_turn_id,
        "nativeItemRef": native_ref(input.native_item_id),
        "parentItemId": null,
        "ordinal": input.ordinal,
        "status": "completed",
        "title": null,
        "startedAt": input.now,
        "completedAt": input.now,
        "updatedAt": input.now,
        "messageId": message_id,
        "text": input.text,
        "createdBy": "agent",
        "creationSource": "provider",
        "type": "user_message",
        "senderThreadId": input.sender_thread_id,
        "inputIntent": "turn_start",
        "attachments": [],
    });
    vec![
        tag.event(
            input.thread_id,
            "message.updated",
            Some(input.root_node_id),
            message,
        ),
        tag.event(
            input.thread_id,
            "turn-item.updated",
            Some(input.root_node_id),
            item,
        ),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn subagent_thread_ids_match_node() {
        // IdAllocator.ts makeDeriveSubagentThread: sha256 of the legacy id, 16 hex chars.
        let id = subagent_thread_id("01a0d5ff-5f36-77f1-afa9-cc3dd93018dc");
        assert!(id.starts_with("thread:subagent:"));
        assert_eq!(id.len(), "thread:subagent:".len() + 16);
    }
}
