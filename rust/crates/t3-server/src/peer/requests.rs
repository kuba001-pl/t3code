//! `PeerLinkRequests`: links an agent asks the user to make. The user picks the machine and
//! access in a card, and their client answers with its addresses and a pairing code that goes
//! straight to the link, never into the transcript or the agent's context. Asking does not wait:
//! the answer reaches the agent as a notification.

use std::collections::HashMap;
use std::sync::{Arc, LazyLock, Mutex, PoisonError};

use serde_json::{Value, json};
use tokio::sync::OwnedMutexGuard;

use super::{Link, LinkInput};
use crate::SharedState;
use crate::auth::encode_uri_component;
use crate::mcp::Caller;
use crate::mcp::tools::delegate::{latest_active_run, read_runs, stable_command_id};
use crate::mcp::tools::failure;
use crate::orchestration::sink::read_payload;
use crate::workspace::wire;

/// Locks by key. A key is active from the first wait on it until its last holder is done.
#[derive(Default)]
struct KeyedLock(Mutex<HashMap<String, Waited>>);

/// How many hold or wait for a key, and its lock.
type Waited = (usize, Arc<tokio::sync::Mutex<()>>);

struct Held {
    lock: &'static KeyedLock,
    key: String,
    _guard: Option<OwnedMutexGuard<()>>,
}

impl Drop for Held {
    fn drop(&mut self) {
        let mut keys = self.lock.0.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some((users, _)) = keys.get_mut(&self.key) {
            *users -= 1;
            if *users == 0 {
                keys.remove(&self.key);
            }
        }
    }
}

impl KeyedLock {
    async fn hold(&'static self, key: &str) -> Held {
        let lock = {
            let mut keys = self.0.lock().unwrap_or_else(PoisonError::into_inner);
            let entry = keys.entry(key.to_owned()).or_default();
            entry.0 += 1;
            entry.1.clone()
        };
        let mut held = Held {
            lock: self,
            key: key.to_owned(),
            _guard: None,
        };
        held._guard = Some(lock.lock_owned().await);
        held
    }

    fn active(&self) -> Vec<String> {
        let keys = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        keys.keys().cloned().collect()
    }
}

/// One answer per card at a time: two answers racing on one card must not both link. Other cards
/// go on while a slow peer holds one.
static ANSWERS: LazyLock<KeyedLock> = LazyLock::new(KeyedLock::default);
/// Per thread, held only to read a card before answering and to record the answer, never while
/// linking. A link ends older cards for the same machine, but not one being answered.
static LIFECYCLE: LazyLock<KeyedLock> = LazyLock::new(KeyedLock::default);

async fn read_card(
    state: &SharedState,
    thread_id: &str,
    item_id: &str,
) -> Result<Option<Value>, String> {
    let (thread_id, item_id) = (thread_id.to_owned(), item_id.to_owned());
    state
        .read(move |connection| {
            // A deleted thread's cards went with it.
            let thread = read_payload(
                connection,
                "orchestration_v2_projection_threads",
                "thread_id",
                &thread_id,
            )?;
            if thread.is_none_or(|thread| !thread["deletedAt"].is_null()) {
                return Ok(None);
            }
            Ok(read_payload(
                connection,
                "orchestration_v2_projection_turn_items",
                "turn_item_id",
                &item_id,
            )?
            .filter(|item| item["threadId"] == thread_id && item["type"] == "link_request"))
        })
        .await
        .map_err(|error| error.to_string())
}

/// The stored link, or nothing once it has expired: an expired link needs a new pairing code,
/// which only the card asks for.
async fn usable_link(state: &SharedState, environment_id: &str) -> Result<Option<Link>, String> {
    let link = super::get(state, environment_id)
        .await
        .map_err(|error| error.message)?;
    Ok(link.filter(|link| !link.expired()))
}

/// Records `outcome` on the card as it was asked.
async fn record(
    state: &SharedState,
    card: &Value,
    outcome: &Value,
    command_id: String,
    wake: Option<Value>,
) -> Result<(), String> {
    let mut command = json!({
        "type": "link_request.record",
        "commandId": command_id,
        "threadId": card["threadId"],
        "runId": card["runId"],
        "nodeId": card["nodeId"],
        "turnItemId": card["id"],
        "reason": card["reason"],
        "answeringTurnItemIds": ANSWERS.active(),
    });
    for key in ["url", "environmentId", "hint", "requestedAccess"] {
        if let Some(value) = card.get(key).filter(|value| !value.is_null()) {
            command[key] = value.clone();
        }
    }
    for (key, value) in outcome.as_object().into_iter().flatten() {
        command[key] = value.clone();
    }
    if let Some(wake) = wake {
        command["wake"] = wake;
    }
    Box::pin(state.orchestrator.dispatch_server_json(command))
        .await
        .map(|_| ())
        .map_err(|error| error.to_string())
}

fn linked_outcome(link: &Link) -> Value {
    json!({
        "linkStatus": "linked",
        "linkedEnvironmentId": link.environment_id,
        "linkedLabel": link.label,
        "linkedAccess": link.access,
    })
}

fn failed(message: impl Into<String>) -> Value {
    json!({"linkStatus": "failed", "failure": message.into()})
}

/// Closes a card still waiting when its agent retries naming a machine linked meanwhile. Nothing
/// wakes the agent: the retry itself returns the link.
async fn close_as_linked(
    state: &SharedState,
    thread_id: &str,
    item_id: &str,
    link: &Link,
) -> Result<(), String> {
    let _answer = ANSWERS.hold(item_id).await;
    let _lifecycle = LIFECYCLE.hold(thread_id).await;
    let Some(card) = read_card(state, thread_id, item_id).await? else {
        return Ok(());
    };
    if card["linkStatus"] != "pending" || card["runId"].is_null() || card["nodeId"].is_null() {
        return Ok(());
    }
    record(
        state,
        &card,
        &linked_outcome(link),
        format!("link-request:{item_id}:linked-on-retry"),
        None,
    )
    .await
}

/// What a retry hears: the card's outcome, without anything the user typed.
fn result_of(card: &Value) -> Value {
    match card["linkStatus"].as_str().unwrap_or_default() {
        "pending" => json!({"status": "pending", "turnItemId": card["id"]}),
        "linked" => json!({
            "status": "linked",
            "environmentId": card["linkedEnvironmentId"],
            "label": card["linkedLabel"].as_str().unwrap_or_else(|| target_of(card)),
            "access": card["linkedAccess"],
        }),
        "failed" => json!({
            "status": "failed",
            "message": card["failure"].as_str().unwrap_or("The link could not be made."),
        }),
        status => json!({"status": status}),
    }
}

/// What the agent's words call the target: its address, its id, or the user's pick.
fn target_of(card: &Value) -> &str {
    card["url"]
        .as_str()
        .or(card["environmentId"].as_str())
        .unwrap_or("a machine")
}

/// `PeerLinkRequests.request`: shows a link card in the calling thread and returns at once. A
/// retry with the same clientRequestId and credential returns the card's current outcome.
pub async fn request(state: &SharedState, caller: &Caller, args: &Value) -> Result<Value, Value> {
    let broken = |message: &str| failure("orchestration_error", message);
    let Some(thread) = &caller.thread else {
        return Err(failure(
            "thread_credential_required",
            "t3_environment_link acts as the calling T3 thread, so it needs an agent running inside T3 Code. This MCP client signed in from outside a thread.",
        ));
    };
    if let Some(disabled) = crate::host::managed_policy::links_disabled() {
        return Err(failure("capability_denied", disabled));
    }
    let text = |key: &str| args.get(key).and_then(Value::as_str);
    if text("url").is_some() && text("environmentId").is_some() {
        return Err(failure(
            "invalid_request",
            "Pass either environmentId or url, not both. Pass neither to let the user pick the machine.",
        ));
    }
    let thread_id = &thread.thread_id;
    let given_key = text("clientRequestId");
    // Turn item ids are global; scope the key to this thread and provider session, since a later
    // session may reuse it.
    let card_id = |key: &str| {
        let parts =
            [thread_id.as_str(), &caller.request_namespace(), key].map(encode_uri_component);
        format!("turn-item:link-request:{}", parts.join(":"))
    };
    // A machine already linked needs no card: the agent can use it now.
    if let Some(environment_id) = text("environmentId")
        && let Some(link) = usable_link(state, environment_id)
            .await
            .map_err(|message| broken(&message))?
    {
        if let Some(key) = given_key {
            close_as_linked(state, thread_id, &card_id(key), &link)
                .await
                .map_err(|message| {
                    broken(&format!("Could not close the link request: {message}"))
                })?;
        }
        return Ok(json!({
            "status": "linked",
            "environmentId": link.environment_id,
            "label": link.label,
            "access": link.access,
        }));
    }
    let key = given_key.map_or_else(|| uuid::Uuid::new_v4().to_string(), str::to_owned);
    let item_id = card_id(&key);
    if given_key.is_some()
        && let Some(card) = read_card(state, thread_id, &item_id)
            .await
            .map_err(|message| broken(&format!("Unable to read the link request: {message}")))?
    {
        return Ok(result_of(&card));
    }
    let runs = read_runs(state, thread_id).await?;
    let Some(run) = latest_active_run(&runs).filter(|run| {
        !run["rootNodeId"].is_null()
            && run["providerInstanceId"] == thread.provider_instance_id.as_str()
    }) else {
        return Err(failure(
            "parent_not_active",
            "Asking to link an environment requires an active run owned by this MCP provider session.",
        ));
    };
    // Anything can answer at an address as any machine, so a card for an address names none.
    let card = json!({
        "id": item_id,
        "threadId": thread_id,
        "runId": run["id"],
        "nodeId": run["rootNodeId"],
        "reason": text("reason").unwrap_or_default(),
        "url": args.get("url"),
        "environmentId": args.get("environmentId"),
        "hint": args.get("hint"),
        "requestedAccess": args.get("requestedAccess"),
    });
    record(
        state,
        &card,
        &json!({"linkStatus": "pending"}),
        stable_command_id(caller, &key, "link-pending"),
        None,
    )
    .await
    .map_err(|message| broken(&format!("Could not record the link request: {message}")))?;
    Ok(json!({"status": "pending", "turnItemId": item_id}))
}

/// The user's answer to a card (`PeerLinkRequestAnswerInput`).
pub enum Answer {
    Link(LinkInput),
    UseExisting(String),
    Decline,
}

/// Links the machine the user picked, or finds the link they chose to keep.
async fn answer_outcome(state: &SharedState, answer: &Answer) -> Value {
    match answer {
        Answer::Decline => json!({"linkStatus": "declined"}),
        Answer::UseExisting(id) => match usable_link(state, id).await {
            Ok(Some(link)) => linked_outcome(&link),
            Ok(None) => failed(
                "That environment is no longer linked here, or its link expired. Link it again.",
            ),
            Err(message) => failed(message),
        },
        Answer::Link(input) => match super::link(state, input, false).await {
            Ok((link, _)) => linked_outcome(&link),
            Err(error) => failed(error.message),
        },
    }
}

/// The notification an answer sends the agent: what the card says, and what to do next. It
/// carries the outcome only, never the pairing code.
fn outcome_notice(card: &Value, outcome: &Value) -> Value {
    let target = target_of(card);
    let (text, status, summary) = match outcome["linkStatus"].as_str() {
        Some("linked") => {
            let label = outcome["linkedLabel"].as_str().unwrap_or(target);
            let id = outcome["linkedEnvironmentId"].as_str().unwrap_or_default();
            let access = outcome["linkedAccess"].as_str().unwrap_or_default();
            (
                format!(
                    "The user linked {label} with {access} access. Pass environmentId {id} to act there: to run a task there and report back in this conversation, use delegate_task with target.environmentId {id}. Use t3_thread_handoff only when the user asks to move this conversation there."
                ),
                "completed",
                format!("Linked {label}"),
            )
        }
        Some("failed") => (
            format!(
                "Linking {target} failed: {}. Call t3_environment_link again if the user still wants it.",
                outcome["failure"]
                    .as_str()
                    .unwrap_or("the other environment refused")
            ),
            "failed",
            format!("Could not link {target}"),
        ),
        _ => (
            format!("The user declined to link {target}."),
            "cancelled",
            format!("Declined to link {target}"),
        ),
    };
    json!({
        "messageId": format!("message:link-request:{}", card["id"].as_str().unwrap_or_default()),
        "text": text,
        "notification": {
            "source": {"kind": "background_task"},
            "outcome": status,
            "summary": summary,
        },
    })
}

fn refused(reason: &str, cause: Option<String>) -> Value {
    let mut error = json!({"_tag": "PeerLinkRequestError", "reason": reason});
    if let Some(cause) = cause {
        error["cause"] = wire::error_defect(cause);
    }
    error
}

/// `PeerLinkRequests.answer`: answers a pending card and tells the agent. A link the other
/// environment refuses closes the card as failed, with its reason.
pub async fn answer(
    state: &SharedState,
    thread_id: &str,
    item_id: &str,
    answer: &Answer,
) -> Result<(), Value> {
    let _answer = ANSWERS.hold(item_id).await;
    let card = {
        let _lifecycle = LIFECYCLE.hold(thread_id).await;
        read_card(state, thread_id, item_id)
            .await
            .map_err(|cause| refused("load_failed", Some(cause)))?
            .filter(|card| !card["runId"].is_null() && !card["nodeId"].is_null())
            .ok_or_else(|| refused("not_found", None))?
    };
    // Any time while the card is open: the agent hears the answer as a notification, whether or
    // not its run is still going.
    if card["linkStatus"] != "pending" {
        return Err(refused("already_answered", None));
    }
    // An id beside an address is what answered there, recorded by an older server. Linking that
    // machine could send its pairing code to the address.
    let outdated = card["url"].is_string()
        && card["environmentId"].is_string()
        && matches!(answer, Answer::Link(input) if input.expected_environment_id.is_some());
    let outcome = if outdated {
        failed("This request is from before an update. Ask for the link again.")
    } else {
        answer_outcome(state, answer).await
    };
    // If Stop closed the card while linking, the card keeps that; the link itself stands and
    // Settings lists it.
    let _lifecycle = LIFECYCLE.hold(thread_id).await;
    record(
        state,
        &card,
        &outcome,
        format!(
            "link-request:{item_id}:{}",
            outcome["linkStatus"].as_str().unwrap_or_default()
        ),
        Some(outcome_notice(&card, &outcome)),
    )
    .await
    .map_err(|cause| refused("record_failed", Some(cause)))
}
