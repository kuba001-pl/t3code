//! Child sessions an ACP v2 agent announces (`subagent_update`, `session_message`). Each becomes a
//! subagent of the turn that works with it and may go on after that turn (`followNativeChild` and
//! `syncNativeChildren` in provider-acp's adapter.ts).

use indexmap::IndexMap;
use serde_json::{Value, json};

use super::acp_adapter::{self, AcpTurn};
use super::acp_subagents::{SubagentUpdate, terminal};
use super::acp_v2::UNKNOWN;
use crate::orchestration::sink::Event;
use crate::orchestration::str_field;
use crate::time::now_iso;

/// What a child says before its card exists.
const WAITING_LIMIT: usize = 256;

/// The subagent a child is shown as, and the provider turn that has it.
#[derive(Clone)]
struct Card {
    task_id: String,
    turn_id: String,
}

struct Child {
    parent: Option<String>,
    status: &'static str,
    result: Option<String>,
    delegation: Option<String>,
    prompt: String,
    title: Option<String>,
    /// Announced without a state; it works once it gets work or says something.
    is_unset: bool,
    card: Option<Card>,
    waiting: Vec<Value>,
}

impl Default for Child {
    fn default() -> Self {
        Self {
            parent: None,
            status: "running",
            result: None,
            delegation: None,
            prompt: String::new(),
            title: None,
            is_unset: false,
            card: None,
            waiting: Vec::new(),
        }
    }
}

struct Settled {
    turn: AcpTurn,
    is_completed: bool,
}

/// A session's children, and the settled turns whose cards they still write.
#[derive(Default)]
pub struct Children {
    sessions: IndexMap<String, Child>,
    turns: Vec<Settled>,
}

/// What an update says about a child session (`AcpSubagentSessionEvent`).
enum Said {
    State {
        child: String,
        status: Option<&'static str>,
        result: Option<String>,
        title: Option<Option<String>>,
    },
    Delegation {
        child: String,
        parent: Option<String>,
        id: String,
        prompt: String,
    },
}

fn unfinished(stop_reason: &Value) -> Option<String> {
    acp_adapter::unfinished_message(stop_reason.as_str()).map(str::to_owned)
}

/// A string, `null` or nothing; `Err` for anything else.
fn optional_text(value: Option<&Value>) -> Result<Option<Option<String>>, ()> {
    match value {
        None => Ok(None),
        Some(Value::Null) => Ok(Some(None)),
        Some(Value::String(text)) => Ok(Some(Some(text.clone()))),
        Some(_) => Err(()),
    }
}

/// `extractAcpSubagentSessionEvent`.
fn said(params: &Value) -> Option<Said> {
    let update = &params["update"];
    if update["sessionUpdate"] != UNKNOWN {
        return None;
    }
    let raw = &update["raw"];
    match str_field(update, "originalSessionUpdate")? {
        "subagent_update" => {
            let title = optional_text(raw.get("title")).ok()?;
            let description = optional_text(raw.get("description")).ok()?;
            let state = raw.get("state").filter(|state| !state.is_null());
            let (status, result) = match state {
                None => (None, None),
                Some(state) => {
                    let name = str_field(state, "state")?;
                    optional_text(state.get("stopReason")).ok()?;
                    let error = match state.get("error") {
                        None | Some(Value::Null) => None,
                        Some(error) => Some(str_field(error, "message")?.to_owned()),
                    };
                    let reason = &state["stopReason"];
                    let message = unfinished(reason);
                    let status = match name {
                        "running" | "requires_action" => "running",
                        _ if reason == "error" || message.is_some() => "failed",
                        _ if reason == "cancelled" || name == "unknown" => "cancelled",
                        _ => "completed",
                    };
                    (Some(status), error.or(message))
                }
            };
            Some(Said::State {
                child: str_field(raw, "sessionId")?.to_owned(),
                status,
                result,
                title: match (title, description) {
                    (None, None) => None,
                    (title, description) => Some(title.flatten().or(description.flatten())),
                },
            })
        }
        "session_message" => {
            let session = str_field(params, "sessionId")?;
            let sender = match raw.get("senderSessionId") {
                None => None,
                Some(sender) => Some(sender.as_str()?),
            };
            let recipient = optional_text(raw.get("recipientSessionId")).ok()?.flatten();
            let mut prompt = Vec::new();
            for block in raw["content"].as_array()? {
                let kind = str_field(block, "type")?;
                let text = match block.get("text") {
                    None => None,
                    Some(text) => Some(text.as_str()?),
                };
                if kind == "text" {
                    prompt.extend(text);
                }
            }
            let id = str_field(raw, "messageId")?.to_owned();
            // Only a message the child received delegates to it, not one it sent.
            if sender == Some(session) || recipient.is_some_and(|to| to != session) {
                return None;
            }
            Some(Said::Delegation {
                child: session.to_owned(),
                parent: sender.map(str::to_owned),
                id,
                prompt: prompt.join("\n"),
            })
        }
        _ => None,
    }
}

impl Children {
    /// Whether anything under `session` works (`hasWorkingDescendant`).
    pub fn works_under(&self, session: &str) -> bool {
        self.sessions.iter().any(|(id, child)| {
            if id == session || child.status != "running" {
                return false;
            }
            let mut parent = child.parent.as_deref();
            // A chain longer than the list goes in circles.
            for _ in 0..=self.sessions.len() {
                match parent {
                    Some(parent) if parent == session => return true,
                    Some(next) => {
                        parent = self
                            .sessions
                            .get(next)
                            .and_then(|child| child.parent.as_deref());
                    }
                    None => return false,
                }
            }
            false
        })
    }

    /// The nearest child from `session` upwards that has a card (`nativeChildOwner`).
    fn owner_of(&self, session: &str) -> Option<String> {
        let mut session = session.to_owned();
        for _ in 0..=self.sessions.len() {
            let child = self.sessions.get(&session)?;
            if child.card.is_some() {
                return Some(session);
            }
            session.clone_from(child.parent.as_ref()?);
        }
        None
    }

    fn card_of(&self, session: &str) -> Option<Card> {
        self.sessions.get(session)?.card.clone()
    }

    fn settled(&mut self, turn_id: &str) -> Option<&mut Settled> {
        let mut turns = self.turns.iter_mut();
        turns.find(|settled| settled.turn.ctx.provider_turn_id == turn_id)
    }

    fn is_completed(&self, turn_id: &str) -> bool {
        self.turns
            .iter()
            .any(|settled| settled.is_completed && settled.turn.ctx.provider_turn_id == turn_id)
    }

    /// A turn ended. It stays while children write to its cards.
    pub fn keep(&mut self, turn: AcpTurn, is_completed: bool) {
        self.turns.push(Settled { turn, is_completed });
        self.forget_unused();
    }

    fn forget_unused(&mut self) {
        let used: Vec<&str> = self
            .sessions
            .values()
            .filter_map(|child| child.card.as_ref())
            .map(|card| card.turn_id.as_str())
            .collect();
        self.turns
            .retain(|settled| used.contains(&settled.turn.ctx.provider_turn_id.as_str()));
    }

    /// The user stopped everything: what still ran is interrupted, and no child is known any more.
    pub fn stop(&mut self) -> Vec<Event> {
        let mut events = Vec::new();
        for mut settled in std::mem::take(&mut self.turns) {
            if settled.is_completed {
                let ended = settled.turn.end_open_subagents("interrupted");
                events.extend(settled.turn.without_stored_nodes(ended));
            }
        }
        self.sessions.clear();
        events
    }

    /// The agent process is gone and its children with it.
    pub fn fail(&mut self, live: Option<&mut AcpTurn>, root: &str) -> Vec<Event> {
        for child in self.sessions.values_mut() {
            if child.status == "running" {
                child.status = "failed";
                child.result = None;
            }
        }
        let mut view = View::new(self, live, root);
        for session in view.known() {
            if view
                .card_status(&session)
                .is_some_and(|status| !terminal(&status))
            {
                if let Some(child) = view.children.sessions.get_mut(&session) {
                    child.result = None;
                }
                view.publish(&session, "failed");
            }
        }
        view.events
    }

    /// Gives the turn that begins the children that work without one.
    pub fn attach(&mut self, live: &mut AcpTurn, root: &str) -> Vec<Event> {
        let mut view = View::new(self, Some(live), root);
        view.sync();
        view.children.forget_unused();
        view.events
    }

    /// Reads a `session/update`. `None` when it is not a child's; otherwise the events, and whether
    /// it calls for a run.
    pub fn follow(
        &mut self,
        live: Option<&mut AcpTurn>,
        root: &str,
        params: &Value,
    ) -> Option<(Vec<Event>, bool)> {
        let mut view = View::new(self, live, root);
        view.follow(params)
            .then_some((view.events, view.calls_for_run))
    }

    /// `stoppedRunQuarantine`: whether an update a stopped agent still sends is a child's.
    pub fn owns(&self, root: &str, params: &Value) -> bool {
        str_field(params, "sessionId").is_some_and(|session| session != root)
            || said(params).is_some()
    }
}

struct View<'a> {
    children: &'a mut Children,
    live: Option<&'a mut AcpTurn>,
    root: &'a str,
    events: Vec<Event>,
    calls_for_run: bool,
}

impl<'a> View<'a> {
    fn new(children: &'a mut Children, live: Option<&'a mut AcpTurn>, root: &'a str) -> Self {
        Self {
            children,
            live,
            root,
            events: Vec::new(),
            calls_for_run: false,
        }
    }

    fn known(&self) -> Vec<String> {
        self.children.sessions.keys().cloned().collect()
    }

    fn child(&mut self, session: &str) -> &mut Child {
        self.children
            .sessions
            .entry(session.to_owned())
            .or_default()
    }

    fn status(&self, session: &str) -> &'static str {
        self.children
            .sessions
            .get(session)
            .map_or("completed", |child| child.status)
    }

    fn is_live(&self, turn_id: &str) -> bool {
        self.live
            .as_ref()
            .is_some_and(|live| live.ctx.provider_turn_id == turn_id)
    }

    /// Whether the turn still writes what its subagents do.
    fn takes_updates(&self, turn_id: &str) -> bool {
        self.is_live(turn_id) || self.children.is_completed(turn_id)
    }

    fn turn(&mut self, turn_id: &str) -> Option<&mut AcpTurn> {
        if self.is_live(turn_id) {
            return self.live.as_deref_mut();
        }
        self.children
            .settled(turn_id)
            .map(|settled| &mut settled.turn)
    }

    fn card_status(&mut self, session: &str) -> Option<String> {
        let card = self.children.card_of(session)?;
        let turn = self.turn(&card.turn_id)?;
        let subagent = turn.subagents.by_task.get(&card.task_id)?;
        str_field(&subagent.task, "status").map(str::to_owned)
    }

    fn write(&mut self, turn_id: &str, work: impl FnOnce(&mut AcpTurn) -> Vec<Event>) {
        let is_live = self.is_live(turn_id);
        let Some(turn) = self.turn(turn_id) else {
            return;
        };
        let mut events = work(turn);
        // Only a running turn writes later text by itself.
        if !is_live {
            events.extend(turn.flush_child_text());
        }
        let events = turn.without_stored_nodes(events);
        self.events.extend(events);
    }

    /// `setNativeChildState`.
    fn set_state(&mut self, session: &str, status: &'static str, result: Option<String>) {
        if status == "running"
            && self.status(session) != "running"
            && let Some(card) = self.children.card_of(session)
        {
            // New work replaces the last result.
            self.write(&card.turn_id, |turn| turn.restart_subagent(&card.task_id));
        }
        let child = self.child(session);
        child.status = status;
        child.result = result;
    }

    /// `publishNativeChildStatus`.
    fn publish(&mut self, session: &str, status: &'static str) {
        let Some(card) = self.children.card_of(session) else {
            return;
        };
        let result = self.child(session).result.clone();
        self.write(&card.turn_id, |turn| {
            let mut events = Vec::new();
            if terminal(status) {
                events.extend(turn.end_child_tools(&card.task_id));
            }
            if let Some(update) = turn.repeat_subagent(&card.task_id, status, result) {
                events.extend(turn.emit_subagent(update, false));
            }
            events
        });
    }

    /// Publishes that `session` ended, once nothing under it works.
    fn publish_if_over(&mut self, session: &str) -> bool {
        let status = self.status(session);
        let is_over = status != "running" && !self.children.works_under(session);
        if is_over {
            self.publish(session, status);
        }
        is_over
    }

    /// `syncNativeChildren`.
    fn sync(&mut self) {
        let Some(live_id) = self
            .live
            .as_ref()
            .map(|live| live.ctx.provider_turn_id.clone())
        else {
            return;
        };
        let root = self.root;
        for session in self.known() {
            if self.child(&session).parent.as_deref() == Some(root) {
                self.sync_child(&session, &live_id);
            }
        }
        for session in self.known() {
            let owner = self.children.owner_of(&session);
            let card = owner.and_then(|owner| self.children.card_of(&owner));
            if !card.is_some_and(|card| self.takes_updates(&card.turn_id)) {
                continue;
            }
            for params in std::mem::take(&mut self.child(&session).waiting) {
                self.project(&params);
            }
            if self.child(&session).card.is_some() {
                self.publish_if_over(&session);
            }
        }
    }

    fn sync_child(&mut self, session: &str, live_id: &str) {
        self.show(session, live_id);
        let Some(card) = self.children.card_of(session) else {
            return;
        };
        let delegation = self
            .child(session)
            .delegation
            .clone()
            .filter(|id| *id != card.task_id);
        let told = delegation.map(|id| format!("{session}:prompt:{id}"));
        let is_new = told.as_ref().is_some_and(|told| {
            self.turn(&card.turn_id)
                .and_then(|turn| turn.subagents.by_task.get(&card.task_id))
                .is_some_and(|subagent| !subagent.has_row(told))
        });
        if is_new && self.status(session) != "running" {
            self.set_state(session, "running", None);
        }
        let works = self.status(session) == "running" || self.children.works_under(session);
        let has_ended = self
            .card_status(session)
            .is_some_and(|status| terminal(&status));
        let is_elsewhere =
            card.turn_id != live_id && (!self.children.is_completed(&card.turn_id) || is_new);
        let has_waiting = !self.child(session).waiting.is_empty();
        if (works && has_ended) || (is_elsewhere && (works || has_waiting)) {
            self.take_over(session, &card, live_id);
        }
        if let Some(told) = told.filter(|_| is_new) {
            let prompt = self.child(session).prompt.clone();
            let Some(card) = self.children.card_of(session) else {
                return;
            };
            self.write(&card.turn_id, |turn| {
                turn.tell_subagent(&card.task_id, &told, &prompt)
            });
        }
    }

    /// A launch tool with the delegation's id claims the child; otherwise the delegation makes
    /// the card.
    fn show(&mut self, session: &str, live_id: &str) {
        let child = self.child(session);
        let (None, Some(task_id)) = (&child.card, child.delegation.clone()) else {
            return;
        };
        let (prompt, title, result) = (
            child.prompt.clone(),
            child.title.clone(),
            child.result.clone(),
        );
        self.write(live_id, |turn| {
            let launched = turn.repeat_subagent(&task_id, "running", result.clone());
            let update = launched.unwrap_or(SubagentUpdate {
                task_id: task_id.clone(),
                child_session_id: None,
                prompt,
                title: None,
                model: None,
                status: "running",
                result,
            });
            let update = SubagentUpdate {
                child_session_id: Some(session.to_owned()),
                title: update.title.clone().or(title),
                ..update
            };
            turn.emit_subagent(update, false)
        });
        let is_shown = self
            .live
            .as_ref()
            .is_some_and(|live| live.subagents.by_task.contains_key(&task_id));
        if is_shown {
            self.child(session).card = Some(Card {
                task_id,
                turn_id: live_id.to_owned(),
            });
        }
    }

    /// The running turn takes a child's card from the turn that had it.
    fn take_over(&mut self, session: &str, card: &Card, live_id: &str) {
        let subagent = self
            .turn(&card.turn_id)
            .and_then(|turn| turn.subagents.by_task.shift_remove(&card.task_id));
        let (Some(subagent), Some(live)) = (subagent, self.live.as_deref_mut()) else {
            return;
        };
        live.adopt_subagent(&card.task_id, session, subagent);
        self.child(session).card = Some(Card {
            task_id: card.task_id.clone(),
            turn_id: live_id.to_owned(),
        });
        self.publish(session, "running");
        self.write(live_id, |turn| turn.repeat_child_tools(&card.task_id));
    }

    /// `projectNativeChildFrame`.
    fn project(&mut self, params: &Value) {
        let session = str_field(params, "sessionId").unwrap_or_default();
        self.child(session);
        let owner = self.children.owner_of(session);
        let card = owner
            .as_ref()
            .and_then(|owner| self.children.card_of(owner));
        let has_ended = owner
            .and_then(|owner| self.card_status(&owner))
            .is_some_and(|status| terminal(&status));
        let is_working = self.status(session) == "running";
        match card {
            Some(card) if self.takes_updates(&card.turn_id) && !(has_ended && is_working) => {
                self.write(&card.turn_id, |turn| {
                    turn.on_native_child_update(&card.task_id, session, &params["update"])
                });
            }
            card => {
                let waiting = &mut self.child(session).waiting;
                if waiting.len() < WAITING_LIMIT {
                    waiting.push(params.clone());
                }
                self.calls_for_run |= card.is_some();
            }
        }
    }

    fn follow(&mut self, params: &Value) -> bool {
        let session = str_field(params, "sessionId").unwrap_or_default();
        let said = said(params).filter(|said| match said {
            // Agents also publish a child's reply on the parent's session, addressed to the parent.
            Said::Delegation { child, parent, .. } => {
                self.children.sessions.get(child).is_some_and(|known| {
                    parent
                        .as_ref()
                        .is_none_or(|parent| known.parent.as_ref() == Some(parent))
                })
            }
            Said::State { .. } => true,
        });
        if let Some(said) = said {
            self.hear(session, said);
            return true;
        }
        if session == self.root || !self.children.sessions.contains_key(session) {
            return false;
        }
        let child = self.child(session);
        if std::mem::take(&mut child.is_unset) {
            child.status = "running";
        }
        let update = &params["update"];
        if update["sessionUpdate"] == "state_update" {
            let (status, result) = if update["state"] == "idle" {
                let reason = &update["stopReason"];
                let message = unfinished(reason);
                let status = if reason == "error" || message.is_some() {
                    "failed"
                } else if reason == "cancelled" {
                    "cancelled"
                } else {
                    "completed"
                };
                let error = str_field(&update["error"], "message").map(str::to_owned);
                (status, error.or(message))
            } else {
                ("running", None)
            };
            self.set_state(session, status, result);
        }
        self.sync();
        self.project(params);
        if let Some(owner) = self.children.owner_of(session) {
            self.publish_if_over(&owner);
        }
        true
    }

    fn hear(&mut self, parent_session: &str, said: Said) {
        let session = match said {
            Said::State {
                child: session,
                status,
                result,
                title,
            } => {
                let is_known = self.children.sessions.contains_key(&session);
                let child = self.child(&session);
                child.parent = Some(parent_session.to_owned());
                if let Some(title) = title {
                    child.title = title;
                }
                if let Some(status) = status {
                    child.is_unset = false;
                    self.set_state(&session, status, result);
                } else if !is_known {
                    child.is_unset = true;
                    child.status = "completed";
                }
                session
            }
            Said::Delegation {
                child: session,
                id,
                prompt,
                ..
            } => {
                let child = self.child(&session);
                child.delegation = Some(id);
                child.prompt = prompt;
                if std::mem::take(&mut child.is_unset) {
                    child.status = "running";
                }
                session
            }
        };
        self.sync();
        let Some(owner) = self.children.owner_of(&session) else {
            return;
        };
        if self.publish_if_over(&owner) {
            return;
        }
        if self
            .card_status(&owner)
            .is_some_and(|status| terminal(&status))
        {
            if self.live.is_some() {
                self.sync();
            } else {
                self.calls_for_run = true;
            }
        }
    }
}

impl AcpTurn {
    /// The subagent as last shown, with another status.
    fn repeat_subagent(
        &self,
        task_id: &str,
        status: &'static str,
        result: Option<String>,
    ) -> Option<SubagentUpdate> {
        let subagent = self.subagents.by_task.get(task_id)?;
        let text = |key: &str| str_field(&subagent.task, key).map(str::to_owned);
        Some(SubagentUpdate {
            task_id: task_id.to_owned(),
            child_session_id: subagent.child_session_id.clone(),
            prompt: text("prompt").unwrap_or_default(),
            title: text("title"),
            model: text("model"),
            status,
            result,
        })
    }

    /// Another turn's subagent goes on in this one.
    fn adopt_subagent(
        &mut self,
        task_id: &str,
        session: &str,
        mut subagent: super::acp_subagents::Subagent,
    ) {
        subagent.task["runId"] = json!(self.ctx.run_id);
        subagent.task["parentNodeId"] = json!(self.ctx.root_node_id);
        subagent.task["status"] = json!("running");
        subagent.task["completedAt"] = Value::Null;
        let task_id = task_id.to_owned();
        let sessions = &mut self.subagents.by_session;
        sessions.insert(session.to_owned(), task_id.clone());
        self.subagents.by_task.insert(task_id, subagent);
    }

    /// The parent gave the subagent more work.
    fn tell_subagent(&mut self, task_id: &str, native_id: &str, prompt: &str) -> Vec<Event> {
        let Some(subagent) = self.subagents.by_task.get_mut(task_id) else {
            return Vec::new();
        };
        let ordinal = subagent.ordinal_of(native_id);
        let provider_thread_id = subagent.task["providerThreadId"].clone();
        let subagent = &self.subagents.by_task[task_id];
        let now = now_iso();
        let mut events = self.child_message_at(subagent, native_id, "user", prompt, ordinal, &now);
        for event in &mut events {
            if event.kind == "turn-item.updated" {
                event.payload["providerThreadId"] = provider_thread_id.clone();
            }
        }
        events
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn announced(raw: &Value, kind: &str) -> Value {
        let mut update = raw.clone();
        update["sessionUpdate"] = json!(kind);
        crate::provider::acp_v2::update(&mut update);
        json!({"sessionId": "root", "update": update})
    }

    #[test]
    fn children_work_under_every_session_above_them() {
        let mut children = Children::default();
        for (child, parent) in [("a", "root"), ("b", "a"), ("x", "y"), ("y", "x")] {
            let mut params = announced(
                &json!({"sessionId": child, "state": {"state": "running"}}),
                "subagent_update",
            );
            params["sessionId"] = json!(parent);
            assert!(children.follow(None, "root", &params).is_some());
        }
        assert!(children.works_under("root") && children.works_under("a"));
        let done = json!({"sessionId": "b", "state": {"state": "idle", "stopReason": "end_turn"}});
        children.follow(None, "root", &announced(&done, "subagent_update"));
        assert!(!children.works_under("a") && children.works_under("root"));
    }

    #[test]
    fn a_message_to_an_unknown_child_is_not_a_delegation() {
        let mut children = Children::default();
        let message = json!({"messageId": "m", "content": [{"type": "text", "text": "Go"}]});
        let params = announced(&message, "session_message");
        assert!(children.follow(None, "root", &params).is_none());
    }
}
