//! `t3_thread_organize` (`toolkits/thread`) and `t3_thread_update` (`ThreadMetadataMcpService`).

use serde_json::{Value, json};

use super::access::{self, unavailable};
use super::{failure, ok};
use crate::SharedState;
use crate::mcp::{Caller, ToolResult};
use crate::orchestration::shell::{Location, read_thread_shells};
use crate::orchestration::str_field;

const PIN_ORDER_DIGITS: &[u8] = b"abcdefghijklmnopqrstuvwxyz";
const LEADING_ORDER_TIER: &str = "0";

fn valid_pin_order_key(key: &str) -> bool {
    let key = key.strip_prefix(LEADING_ORDER_TIER).unwrap_or(key);
    !key.is_empty()
        && key.bytes().all(|b| PIN_ORDER_DIGITS.contains(&b))
        && key.as_bytes().last() != Some(&PIN_ORDER_DIGITS[0])
}

fn digit(c: Option<u8>) -> Option<usize> {
    c.and_then(|c| PIN_ORDER_DIGITS.iter().position(|d| *d == c))
}

/// `pinOrderMidpoint`.
fn midpoint(a: &str, b: &str) -> String {
    let (ab, bb) = (a.as_bytes(), b.as_bytes());
    if !b.is_empty() {
        let mut n = 0;
        while ab.get(n).copied().unwrap_or(PIN_ORDER_DIGITS[0]) == bb.get(n).copied().unwrap_or(0)
            && n < bb.len()
        {
            n += 1;
        }
        if n > 0 {
            return format!("{}{}", &b[..n], midpoint(a.get(n..).unwrap_or(""), &b[n..]));
        }
    }
    let digit_a = if a.is_empty() {
        0
    } else {
        digit(ab.first().copied()).unwrap_or(0)
    };
    let digit_b = if b.is_empty() {
        PIN_ORDER_DIGITS.len()
    } else {
        digit(bb.first().copied()).unwrap_or(0)
    };
    if digit_b - digit_a > 1 {
        // `Math.round((a + b) / 2)`: halves round up.
        return (PIN_ORDER_DIGITS[(digit_a + digit_b).div_ceil(2)] as char).to_string();
    }
    if b.len() > 1 {
        return b[..1].to_owned();
    }
    format!(
        "{}{}",
        PIN_ORDER_DIGITS[digit_a] as char,
        midpoint(a.get(1..).unwrap_or(""), "")
    )
}

/// `pinOrderKeyBetween(null, after)`.
fn key_before(after: Option<&str>) -> Option<String> {
    let b = after.unwrap_or("");
    if !b.is_empty() && !valid_pin_order_key(b) {
        return None;
    }
    if let Some(rest) = b.strip_prefix(LEADING_ORDER_TIER) {
        return Some(format!("{LEADING_ORDER_TIER}{}", midpoint("", rest)));
    }
    Some(midpoint("", b))
}

/// `topOfPinnedRunKey`: before the smallest pinned key, best effort.
async fn top_of_pinned_key(state: &SharedState) -> Option<String> {
    let shells = state
        .read(|connection| read_thread_shells(connection, Location::Active))
        .await
        .ok()?;
    let first = shells
        .iter()
        .filter(|shell| shell.get("pinnedAt").is_some_and(|p| !p.is_null()))
        .filter_map(|shell| str_field(shell, "pinOrderKey"))
        .min()
        .map(str::to_owned);
    key_before(first.as_deref())
}

async fn dispatch(state: &SharedState, command: Value) -> ToolResult {
    match state.orchestrator.dispatch_json(command).await {
        Ok(at) => ok(access::sequence(at)),
        Err(crate::orchestration::engine::CommitError::Refused(refusal))
            if !refusal.0.is_empty() =>
        {
            Err(failure(
                "orchestration_error",
                &refusal.0.chars().take(1000).collect::<String>(),
            ))
        }
        Err(_) => Err(unavailable()),
    }
}

pub async fn organize(state: &SharedState, caller: &Caller, args: &Value) -> ToolResult {
    let thread_id = str_field(args, "threadId");
    access::writes_threads(state, caller, &[thread_id]).await?;
    let context = access::read_caller(state, caller).await?;
    let target = access::target_thread(&context, thread_id)?;
    let Some(shell) = access::shell(state, &target).await? else {
        return Err(access::thread_not_found(
            caller,
            "The thread was not found.",
        ));
    };
    let id = shell["id"].as_str().unwrap_or_default().to_owned();
    let command_id = access::new_command_id();
    let action = str_field(args, "action").unwrap_or_default();
    let mut command = json!({"commandId": command_id, "threadId": id});
    match action {
        "settle" => {
            let own = context
                .shell
                .as_ref()
                .is_some_and(|caller_shell| caller_shell["id"] == id.as_str());
            if own && !shell["activeRunId"].is_null() {
                // Settling the agent's own thread waits for its turn to end.
                return ok(json!({"settlesWhenTurnEnds": true}));
            }
            command["type"] = json!("thread.settle");
        }
        "snooze" => {
            let Some(until) = args.get("snoozedUntil") else {
                return Err(failure("invalid_request", "snooze requires snoozedUntil."));
            };
            command["type"] = json!("thread.snooze");
            command["snoozedUntil"] = until.clone();
        }
        "unsnooze" | "unsettle" => {
            command["type"] = json!(format!("thread.{action}"));
            command["reason"] = json!("user");
        }
        "mark_unread" => command["type"] = json!("thread.mark-unread"),
        "pin" => {
            command["type"] = json!("thread.pin");
            if let Some(key) = top_of_pinned_key(state).await {
                command["orderKey"] = json!(key);
            }
        }
        _ => command["type"] = json!(format!("thread.{action}")),
    }
    dispatch(state, command).await
}

/// `firstLineTitle`.
fn first_line_title(title: &str) -> Option<String> {
    title
        .split(['\r', '\n', '\u{2028}', '\u{2029}'])
        .find(|line| !line.trim().is_empty())
        .map(|line| line.trim().to_owned())
}

pub async fn update(state: &SharedState, caller: &Caller, args: &Value) -> ToolResult {
    access::writes_threads(state, caller, &[str_field(args, "threadId")]).await?;
    access::require_orchestration(caller)?;
    let Some(thread_id) = str_field(args, "threadId")
        .map(str::to_owned)
        .or_else(|| caller.thread.as_ref().map(|t| t.thread_id.clone()))
    else {
        return Err(failure(
            "target_required",
            "Pass threadId: this MCP client is not running inside a T3 thread.",
        ));
    };
    if access::shell(state, &thread_id).await?.is_none() {
        return Err(access::thread_not_found(
            caller,
            &format!("Thread {thread_id} was not found."),
        ));
    }
    let action = str_field(args, "action").unwrap_or_default().to_owned();
    let key = str_field(args, "clientRequestId")
        .map(str::to_owned)
        .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
    let part = super::threads::uri_component;
    let command_id = format!(
        "command:mcp:{}:thread-update:{}:{}:{}",
        part(&caller.request_namespace()),
        part(&thread_id),
        part(&action),
        part(&key)
    );
    let mut command = json!({
        "type": "thread.metadata.update",
        "commandId": command_id,
        "threadId": thread_id,
    });
    if action == "rename" {
        let title = str_field(args, "title");
        if let Some(title) = title.map(|t| first_line_title(t).unwrap_or_else(|| t.to_owned())) {
            command["title"] = json!(title);
        }
    } else {
        command["regenerateTitle"] = json!(true);
    }
    let sequence = state
        .orchestrator
        .dispatch_json(command)
        .await
        .map_err(|error| {
            failure(
                "orchestration_error",
                &format!("Unable to {action} for thread {thread_id}: {error}"),
            )
        })?;
    let id = command_id.clone();
    let event: Option<Value> = state
        .read(move |connection| {
            use rusqlite::OptionalExtension as _;
            connection
                .query_row(
                    "SELECT payload_json FROM orchestration_events
                     WHERE command_id = ?1 AND event_type = 'thread.metadata-updated'
                     ORDER BY sequence LIMIT 1",
                    [id],
                    |row| row.get::<_, String>(0),
                )
                .optional()
        })
        .await
        .ok()
        .flatten()
        .and_then(|text| serde_json::from_str(&text).ok());
    let thread = match event {
        Some(thread) => thread,
        None => access::shell(state, &thread_id).await?.ok_or_else(|| {
            failure(
                "orchestration_error",
                &format!("Thread {thread_id} metadata update completed without a resultant state."),
            )
        })?,
    };
    let regeneration = &thread["titleRegeneration"];
    ok(json!({
        "threadId": thread["id"],
        "action": action,
        "commandId": command_id,
        "sequence": sequence,
        "title": thread["title"],
        "titleRegeneration": if regeneration.is_null() {
            Value::Null
        } else {
            json!({"requestId": regeneration["requestId"], "startedAt": regeneration["startedAt"]})
        },
        "linkedPullRequest": thread.get("linkedPullRequest").cloned().unwrap_or(Value::Null),
        "updatedAt": thread["updatedAt"],
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pin_keys_sort_before_the_first() {
        assert_eq!(key_before(None).as_deref(), Some("n"));
        assert_eq!(key_before(Some("n")).as_deref(), Some("h"));
        assert_eq!(key_before(Some("0n")).as_deref(), Some("0h"));
        assert_eq!(key_before(Some("ab")).as_deref(), Some("aan"));
        assert_eq!(key_before(Some("zz")).as_deref(), Some("n"));
        assert_eq!(key_before(Some("b")).as_deref(), Some("an"));
        assert_eq!(key_before(Some("a")), None);
    }
}
