//! `McpClientInput`: asking the person behind the calling MCP client to approve something, by MCP
//! elicitation. A client with a session is asked over that session (the call's answer turns into
//! a stream carrying `elicitation/create`, and the reply comes back as its own POST); a sessionless
//! client is asked by answering the call with `input_required`, and calls again with the reply.
//!
//! The thread's requests are also kept (`McpProviderSessions.recordApprovalRequest`), so a
//! provider adapter that shows T3 Code's own requests can tell them apart and leave the person's
//! answer; for such a provider instance only that answer is an approval.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};

use serde_json::{Map, Value, json};
use tokio::sync::{mpsc, oneshot};

use super::{Caller, locked};
use crate::SharedState;

/// `MAX_KEPT_APPROVAL_REQUESTS`.
const MAX_KEPT: usize = 8;

/// What the caller's client can be asked through, for one tool call.
#[derive(Default)]
pub struct ClientInput {
    /// `McpRequestContext.clientCapabilities`.
    pub capabilities: Value,
    /// A session client: where server-to-client requests go, and their waiting replies.
    pub session: Option<SessionAsker>,
    /// A sessionless call: `inputResponses` and `requestState` it brought.
    pub responses: Option<Map<String, Value>>,
    pub request_state: Option<String>,
    /// The `input_required` this call answers with, once a handler asked.
    pub request: Mutex<Option<Value>>,
}

/// One session's server-to-client requests for the call being answered.
pub struct SessionAsker {
    pub outgoing: mpsc::UnboundedSender<Value>,
    pub pending: Arc<Pending>,
}

/// Server-to-client requests waiting for their reply, by session and request id.
#[derive(Default)]
pub struct Pending {
    next_id: std::sync::atomic::AtomicU64,
    waiting: Mutex<HashMap<(String, String), oneshot::Sender<Value>>>,
}

impl Pending {
    fn register(&self, session: &str) -> (u64, oneshot::Receiver<Value>) {
        let id = self
            .next_id
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
            + 1;
        let (tx, rx) = oneshot::channel();
        locked(&self.waiting).insert((session.to_owned(), id.to_string()), tx);
        (id, rx)
    }

    /// A client's reply (`result` or `error`) to request `id`; false when nothing waits on it.
    pub fn answer(&self, session: &str, id: &Value, reply: Value) -> bool {
        let key = (session.to_owned(), id_key(id));
        match locked(&self.waiting).remove(&key) {
            Some(tx) => tx.send(reply).is_ok(),
            None => false,
        }
    }

    /// A session that ends leaves its requests unanswered.
    pub fn end_session(&self, session: &str) {
        locked(&self.waiting).retain(|(owner, _), _| owner != session);
    }
}

fn id_key(id: &Value) -> String {
    match id {
        Value::String(text) => text.clone(),
        other => other.to_string(),
    }
}

/// Carried on [`Caller`]; equal whatever it holds, so callers still compare by who they are.
#[derive(Clone, Default)]
pub struct InputSlot(pub Option<Arc<ClientInput>>, pub Option<String>);

impl std::fmt::Debug for InputSlot {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("InputSlot")
    }
}

impl PartialEq for InputSlot {
    fn eq(&self, _: &Self) -> bool {
        true
    }
}

impl Eq for InputSlot {}

impl InputSlot {
    fn input(&self) -> Option<&ClientInput> {
        self.0.as_deref()
    }

    /// Whether the call came over the sessionless protocol, which reports a call's bad arguments in
    /// its result.
    pub fn is_stateless(&self) -> bool {
        self.0.is_some() && self.1.is_none()
    }

    pub fn is_continuation(&self) -> bool {
        self.input()
            .is_some_and(|input| input.responses.is_some() || input.request_state.is_some())
    }

    fn session_id(&self) -> &str {
        self.1.as_deref().unwrap_or_default()
    }

    /// Whether a handler asked for input this call; such a call is retried and counted then.
    pub fn has_request(&self) -> bool {
        self.input()
            .is_some_and(|input| locked(&input.request).is_some())
    }

    /// The `input_required` a handler left, which then answers the call.
    pub fn take_request(&self) -> Option<Value> {
        self.input().and_then(|input| locked(&input.request).take())
    }
}

/// `McpClientInput.Approval`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Approval {
    Accepted,
    Declined,
    Unconfirmed,
    Asked,
    Unavailable,
}

/// `KeptApprovalRequest`.
#[derive(Clone, Debug)]
pub struct KeptRequest {
    pub id: String,
    pub message: String,
    pub push_hooks: Option<Value>,
    pub state: Option<String>,
    pub approved: Option<bool>,
}

/// The approval half of `McpProviderSessions`.
#[derive(Default)]
pub struct ApprovalRequests {
    kept: Mutex<HashMap<String, Vec<KeptRequest>>>,
    shown_by: Mutex<HashSet<String>>,
}

impl ApprovalRequests {
    pub fn record(
        &self,
        thread_id: &str,
        message: &str,
        push_hooks: Option<Value>,
        state: &str,
    ) -> String {
        let id = uuid::Uuid::new_v4().to_string();
        let mut kept = locked(&self.kept);
        let list = kept.entry(thread_id.to_owned()).or_default();
        list.push(KeptRequest {
            id: id.clone(),
            message: message.to_owned(),
            push_hooks,
            state: Some(state.to_owned()),
            approved: None,
        });
        if list.len() > MAX_KEPT {
            let excess = list.len() - MAX_KEPT;
            list.drain(..excess);
        }
        id
    }

    pub fn find(&self, thread_id: &str, message: &str) -> Option<KeptRequest> {
        locked(&self.kept)
            .get(thread_id)?
            .iter()
            .find(|kept| kept.message == message)
            .cloned()
    }

    pub fn take(&self, thread_id: &str, id: &str) -> Option<KeptRequest> {
        let mut kept = locked(&self.kept);
        let list = kept.get_mut(thread_id)?;
        let at = list.iter().position(|request| request.id == id)?;
        let taken = list.remove(at);
        if list.is_empty() {
            kept.remove(thread_id);
        }
        Some(taken)
    }

    pub fn forget(&self, thread_id: &str, id: &str) {
        self.take(thread_id, id);
    }

    /// An adapter that shows T3's own requests says so for its provider instance.
    pub fn shows(&self, provider_instance_id: &str) {
        locked(&self.shown_by).insert(provider_instance_id.to_owned());
    }

    pub fn are_shown(&self, provider_instance_id: &str) -> bool {
        locked(&self.shown_by).contains(provider_instance_id)
    }

    /// The person's answer in the app counts for every request of the thread asking `message`
    /// that has none yet: a request's first answer stands.
    pub fn answer(&self, thread_id: &str, message: &str, approved: bool) {
        if let Some(list) = locked(&self.kept).get_mut(thread_id) {
            for request in list
                .iter_mut()
                .filter(|r| r.message == message && r.approved.is_none())
            {
                request.approved = Some(approved);
            }
        }
    }

    pub fn clear(&self, thread_id: &str) {
        locked(&self.kept).remove(thread_id);
    }
}

/// `RECORDED_STATE`: a request kept with the thread goes out with its record's id after its state.
fn sent_state(request_state: &str) -> (String, Option<String>) {
    if let Some((state, id)) = request_state.rsplit_once(" request=")
        && id.len() == 36
        && id.chars().all(|c| c.is_ascii_hexdigit() || c == '-')
    {
        return (state.to_owned(), Some(id.to_owned()));
    }
    (request_state.to_owned(), None)
}

/// `accepted`: ends request `id` and reads the client's "accept" for it.
fn accepted(
    state: &SharedState,
    caller: &Caller,
    id: Option<&str>,
    for_state: Option<&str>,
) -> Approval {
    let Some(thread) = &caller.thread else {
        return Approval::Accepted;
    };
    let requests = &state.orchestrator.providers.mcp.approvals;
    let request = id.and_then(|id| requests.take(&thread.thread_id, id));
    if !requests.are_shown(&thread.provider_instance_id) {
        return Approval::Accepted;
    }
    match request {
        Some(request)
            if request.approved == Some(true)
                && for_state.is_none_or(|s| request.state.as_deref() == Some(s)) =>
        {
            Approval::Accepted
        }
        _ => Approval::Unconfirmed,
    }
}

/// `McpClientInput.answered`: the reply this call brings to `key`, with the state it answers.
pub fn answered(state: &SharedState, caller: &Caller, key: &str) -> Option<(String, Approval)> {
    let input = caller.input.input()?;
    let answer = input.responses.as_ref()?.get(key)?;
    let request_state = input.request_state.as_deref()?;
    let (sent, id) = sent_state(request_state);
    if answer["action"] == "accept" {
        let approval = accepted(state, caller, id.as_deref(), Some(&sent));
        return Some((sent, approval));
    }
    if let (Some(thread), Some(id)) = (&caller.thread, &id) {
        state
            .orchestrator
            .providers
            .mcp
            .approvals
            .forget(&thread.thread_id, id);
    }
    Some((sent, Approval::Declined))
}

/// `McpClientInput.askApproval`.
pub async fn ask_approval(
    state: &SharedState,
    caller: &Caller,
    key: &str,
    for_state: &str,
    message: &str,
    push_hooks: Option<Value>,
) -> Approval {
    let Some(input) = caller.input.input() else {
        return Approval::Unavailable;
    };
    // The request is a form. A client that names no mode takes forms; one naming only URLs does not.
    let Some(elicitation) = input
        .capabilities
        .get("elicitation")
        .filter(|e| e.is_object())
    else {
        return Approval::Unavailable;
    };
    if elicitation.get("form").is_none() && elicitation.get("url").is_some() {
        return Approval::Unavailable;
    }
    let consent_form = json!({"type": "object", "properties": {}});
    let thread = caller.thread.as_ref();
    let record = || {
        thread.map(|thread| {
            state.orchestrator.providers.mcp.approvals.record(
                &thread.thread_id,
                message,
                push_hooks.clone(),
                for_state,
            )
        })
    };

    if let Some(session) = &input.session {
        let recorded = record();
        let (id, reply) = session.pending.register(caller.input.session_id());
        let request = json!({
            "jsonrpc": "2.0",
            "method": "elicitation/create",
            "params": {"message": message, "requestedSchema": consent_form},
            "id": id,
        });
        let answer = if session.outgoing.send(request).is_ok() {
            reply.await.ok()
        } else {
            None
        };
        let approval = match answer {
            Some(reply) if reply["result"]["action"] == "accept" => {
                accepted(state, caller, recorded.as_deref(), None)
            }
            // A request that ends without an answer is not an approval.
            _ => Approval::Declined,
        };
        if let (Some(thread), Some(recorded)) = (thread, &recorded) {
            state
                .orchestrator
                .providers
                .mcp
                .approvals
                .forget(&thread.thread_id, recorded);
        }
        return approval;
    }

    let sent = input.request_state.as_deref().map(sent_state);
    if let (Some(answer), Some((sent_state, sent_id))) = (
        input.responses.as_ref().and_then(|r| r.get(key)),
        sent.as_ref(),
    ) && sent_state == for_state
    {
        if answer["action"] == "accept" {
            return accepted(state, caller, sent_id.as_deref(), Some(sent_state));
        }
        if let (Some(thread), Some(id)) = (thread, sent_id) {
            state
                .orchestrator
                .providers
                .mcp
                .approvals
                .forget(&thread.thread_id, id);
        }
        return Approval::Declined;
    }
    if let (Some(thread), Some((_, Some(id)))) = (thread, &sent) {
        state
            .orchestrator
            .providers
            .mcp
            .approvals
            .forget(&thread.thread_id, id);
    }
    let recorded = record();
    let request_state = match &recorded {
        Some(id) => format!("{for_state} request={id}"),
        None => for_state.to_owned(),
    };
    *locked(&input.request) = Some(json!({
        "inputRequests": {key: {"method": "elicitation/create", "params": {
            "mode": "form", "message": message, "requestedSchema": consent_form,
        }}},
        "requestState": request_state,
    }));
    Approval::Asked
}
