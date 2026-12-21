//! The `scheduledTasks.*` RPCs (`ws.ts`), with the scopes `RpcAuthorization.ts` asks for.

use serde_json::{Value, json};

use super::TaskError;
use crate::SharedState;
use crate::auth::Session;
use crate::rpc::Reply;
use crate::workspace::wire::{die, fail, require, str_field, success};

const READ: &str = "orchestration:read";
const OPERATE: &str = "orchestration:operate";

fn reply(result: Result<Value, TaskError>) -> Reply {
    match result {
        Ok(value) => success(value),
        Err(error) => fail(error.to_wire()),
    }
}

/// `ScheduledTaskUpsertInput`'s decode: ids and text trimmed and refused when blank, and the
/// interval floor, with the schema's issue wording.
fn decode_upsert(payload: &Value) -> Result<Value, String> {
    let mut input = payload.clone();
    let trimmed = |input: &mut Value, key: &str| -> Result<(), String> {
        if let Some(Value::String(text)) = input.get_mut(key) {
            let value = text.trim();
            if value.is_empty() {
                return Err(format!("Expected a non-blank string\n  at [\"{key}\"]"));
            }
            *text = value.to_owned();
        }
        Ok(())
    };
    for key in ["id", "commandId", "title", "prompt"] {
        trimmed(&mut input, key)?;
    }
    if input["schedule"]["type"] == "interval" && input["schedule"].get("everyMs").is_none() {
        return Err("Missing key\n  at [\"schedule\"][\"everyMs\"]".into());
    }
    if input["schedule"]["type"] == "interval"
        && input["schedule"]["everyMs"]
            .as_f64()
            .is_some_and(|ms| ms < super::schedule::MIN_INTERVAL_MS as f64)
    {
        return Err(format!(
            "Expected a value greater than or equal to {}\n  at [\"schedule\"][\"everyMs\"]",
            super::schedule::MIN_INTERVAL_MS
        ));
    }
    for key in ["projectId", "threadId", "gateScript"] {
        trimmed(&mut input, key)?;
    }
    Ok(input)
}

/// `withVisibleWebhookUrls`: a session that cannot run tasks does not see their URLs.
fn visible(list: Value, operates: bool) -> Value {
    if operates {
        return list;
    }
    let mut list = list;
    if let Some(tasks) = list["tasks"].as_array_mut() {
        for task in tasks {
            if let Some(fields) = task.as_object_mut() {
                fields.remove("webhook");
            }
        }
    }
    list
}

fn subscribe(state: &SharedState, session: &Session) -> Reply {
    let (tx, rx) = tokio::sync::mpsc::channel(4);
    let state = state.clone();
    let operates = session.has_scope(OPERATE);
    let mut changes = super::service(&state).subscribe();
    tokio::spawn(async move {
        loop {
            match super::list(&state).await {
                Ok(list) => {
                    if tx.send(vec![visible(list, operates)]).await.is_err() {
                        return;
                    }
                }
                Err(_) => return,
            }
            match changes.recv().await {
                Ok(()) | Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {}
                Err(tokio::sync::broadcast::error::RecvError::Closed) => return,
            }
            if tx.is_closed() {
                return;
            }
        }
    });
    Reply::Feed(rx)
}

pub async fn dispatch(
    state: &SharedState,
    session: &Session,
    tag: &str,
    payload: &Value,
) -> Option<Reply> {
    let scope = match tag {
        "scheduledTasks.subscribe" => READ,
        "scheduledTasks.upsert"
        | "scheduledTasks.setEnabled"
        | "scheduledTasks.delete"
        | "scheduledTasks.runNow"
        | "scheduledTasks.rotateWebhookToken"
        | "scheduledTasks.listWebhookDeliveries"
        | "scheduledTasks.getWebhookDelivery" => OPERATE,
        _ => return None,
    };
    if let Some(denied) = require(session, &[scope]) {
        return Some(denied);
    }
    let id = || str_field(payload, "id").map(str::to_owned);
    let any_outcome = payload["acceptAnyOutcome"] == true;
    Some(match tag {
        "scheduledTasks.subscribe" => subscribe(state, session),
        "scheduledTasks.upsert" => match decode_upsert(payload) {
            Err(defect) => die(defect),
            Ok(input) => reply(
                super::upsert(state, &input)
                    .await
                    .map(|task| json!({"task": task})),
            ),
        },
        "scheduledTasks.setEnabled" => match id() {
            Err(reply) => reply,
            Ok(id) => reply(
                super::set_enabled(state, &id, payload["enabled"] == true)
                    .await
                    .map(|task| json!({"task": task})),
            ),
        },
        "scheduledTasks.delete" => match id() {
            Err(reply) => reply,
            Ok(id) => reply(super::delete(state, &id).await),
        },
        "scheduledTasks.runNow" => match id() {
            Err(reply) => reply,
            Ok(id) => reply(
                super::run_now(state, &id)
                    .await
                    .map(|report| json!({"task": report.task})),
            ),
        },
        "scheduledTasks.rotateWebhookToken" => match id() {
            Err(reply) => reply,
            Ok(id) => reply(
                super::rotate_webhook_token(state, &id)
                    .await
                    .map(|task| json!({"task": task})),
            ),
        },
        "scheduledTasks.listWebhookDeliveries" => match id() {
            Err(reply) => reply,
            Ok(id) => reply(super::list_webhook_deliveries(state, &id, any_outcome).await),
        },
        _ => match (id(), str_field(payload, "deliveryId")) {
            (Err(reply), _) | (_, Err(reply)) => reply,
            (Ok(id), Ok(delivery)) => {
                reply(super::get_webhook_delivery(state, &id, delivery, any_outcome).await)
            }
        },
    })
}
