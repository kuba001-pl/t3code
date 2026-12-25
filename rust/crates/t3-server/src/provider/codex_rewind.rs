//! Rewinding a Codex conversation (`CodexAdapterV2.rollbackThread`, `CodexThreadRevert.ts`): the
//! turns after the kept one are found newest-first with `thread/turns/list` and dropped with
//! `thread/revert`. A thread this app-server does not have loaded is resumed first.
//!
//! Not ported: stopping the thread's running subagents before the revert (subagents are not
//! mapped by this port's Codex adapter).

use std::collections::HashSet;
use std::sync::Arc;

use serde_json::{Value, json};

use super::acp::AcpClient;
use super::{ProviderError, Providers, failed};
use crate::orchestration::str_field;

/// What the rewind needs from the thread and the checkpoint it goes back to.
pub struct Rewind<'a> {
    pub thread_id: &'a str,
    pub cwd: &'a str,
    pub model: &'a str,
    pub provider_thread: &'a Value,
    /// The provider turn kept as the conversation head; none rewinds to the thread start.
    pub target_turn: Option<&'a Value>,
    pub provider_thread_turns: &'a [Value],
}

/// `isTerminalProviderTurn`: a turn Codex ran to an end (control turns never reach Codex).
fn terminal(turn: &Value) -> bool {
    !turn["nativeTurnRef"].is_null()
        && matches!(
            str_field(turn, "status"),
            Some("completed" | "interrupted" | "failed" | "cancelled")
        )
}

/// `resolveCodexRollbackTurns`: the turns the rewind removes.
fn rollback_turns<'a>(rewind: &'a Rewind<'_>) -> Result<Vec<&'a Value>, ProviderError> {
    let provider_thread_id = str_field(rewind.provider_thread, "id").unwrap_or_default();
    let Some(target) = rewind.target_turn else {
        return Ok(rewind
            .provider_thread_turns
            .iter()
            .filter(|turn| terminal(turn))
            .collect());
    };
    let target_id = str_field(target, "id").unwrap_or_default();
    if str_field(target, "providerThreadId") != Some(provider_thread_id) {
        return Err(failed(format!(
            "Cannot roll back Codex thread {provider_thread_id} to provider turn {target_id}: target turn belongs to provider thread {}.",
            str_field(target, "providerThreadId").unwrap_or_default()
        )));
    }
    let Some(boundary) = rewind
        .provider_thread_turns
        .iter()
        .find(|turn| str_field(turn, "id") == Some(target_id))
    else {
        return Err(failed(format!(
            "Cannot roll back Codex thread {provider_thread_id} to provider turn {target_id}: target turn was not found in durable provider turn history."
        )));
    };
    let ordinal = boundary["ordinal"].as_i64().unwrap_or_default();
    Ok(rewind
        .provider_thread_turns
        .iter()
        .filter(|turn| turn["ordinal"].as_i64().unwrap_or_default() > ordinal && terminal(turn))
        .collect())
}

async fn turns_page(
    client: &AcpClient,
    thread_id: &str,
    cursor: &Value,
    limit: usize,
) -> Result<Value, ProviderError> {
    Ok(client
        .request(
            "thread/turns/list",
            json!({"threadId": thread_id, "cursor": cursor, "limit": limit,
                "sortDirection": "desc", "itemsView": "summary"}),
        )
        .await?)
}

fn repeated_cursor() -> ProviderError {
    failed("Thread history pagination repeated a cursor.")
}

/// `thread/revert` before `before`, or the thread as it is when nothing is reverted.
async fn revert_before(
    client: &AcpClient,
    thread_id: &str,
    before: Option<String>,
) -> Result<Value, ProviderError> {
    Ok(match before {
        Some(before) => {
            client
                .request(
                    "thread/revert",
                    json!({"threadId": thread_id, "beforeTurnId": before}),
                )
                .await?
        }
        None => {
            client
                .request(
                    "thread/read",
                    json!({"threadId": thread_id, "includeTurns": false}),
                )
                .await?
        }
    })
}

/// `revertCodexThreadAfterTurn`: reverts every turn newer than `kept`.
async fn revert_after_turn(
    client: &AcpClient,
    thread_id: &str,
    kept: &str,
    expected: usize,
) -> Result<Value, ProviderError> {
    let mut oldest_reverted: Option<String> = None;
    let mut cursor = Value::Null;
    let mut visited = HashSet::new();
    loop {
        if !visited.insert(cursor.to_string()) {
            return Err(repeated_cursor());
        }
        let page = turns_page(client, thread_id, &cursor, (expected + 1).min(100)).await?;
        for turn in page["data"].as_array().into_iter().flatten() {
            let id = str_field(turn, "id").unwrap_or_default();
            if id == kept {
                return revert_before(client, thread_id, oldest_reverted).await;
            }
            oldest_reverted = Some(id.to_owned());
        }
        cursor = page["nextCursor"].clone();
        if cursor.is_null() {
            return Err(failed(format!(
                "Turn {kept} is not in Codex thread {thread_id}."
            )));
        }
    }
}

/// `revertCodexThread`: reverts the newest `count` turns.
async fn revert_count(
    client: &AcpClient,
    thread_id: &str,
    count: usize,
) -> Result<Value, ProviderError> {
    let mut remaining = count;
    let mut before: Option<String> = None;
    let mut cursor = Value::Null;
    let mut visited = HashSet::new();
    while remaining > 0 {
        if !visited.insert(cursor.to_string()) {
            return Err(repeated_cursor());
        }
        let page = turns_page(client, thread_id, &cursor, remaining.min(100)).await?;
        for turn in page["data"].as_array().into_iter().flatten() {
            before = str_field(turn, "id").map(str::to_owned);
            remaining -= 1;
            if remaining == 0 {
                break;
            }
        }
        cursor = page["nextCursor"].clone();
        if cursor.is_null() {
            break;
        }
    }
    revert_before(client, thread_id, before).await
}

/// What `CodexAdapterV2.forkThread` needs besides the request's runtime params.
pub(crate) struct Fork<'a> {
    pub source_provider_thread: &'a Value,
    pub source_provider_turns: &'a [Value],
    pub provider_turn_id: Option<&'a str>,
}

/// `resolveCodexForkBoundary`: `lastTurnId` when the boundary turn has a native id, else how
/// many later turns the fork must revert.
pub(crate) fn fork_boundary(fork: &Fork<'_>) -> Result<(Option<String>, usize), ProviderError> {
    let Some(turn_id) = fork.provider_turn_id else {
        return Ok((None, 0));
    };
    let source_id = str_field(fork.source_provider_thread, "id").unwrap_or_default();
    let turns: Vec<&Value> = fork
        .source_provider_turns
        .iter()
        .filter(|turn| str_field(turn, "providerThreadId") == Some(source_id))
        .collect();
    let Some(boundary) = turns
        .iter()
        .find(|turn| str_field(turn, "id") == Some(turn_id))
    else {
        return Err(failed(format!(
            "Cannot fork Codex thread from provider turn {turn_id}: source turn was not found in provider thread {source_id}."
        )));
    };
    let ordinal = boundary["ordinal"].as_i64().unwrap_or_default();
    let rollback = turns
        .iter()
        .filter(|turn| turn["ordinal"].as_i64().unwrap_or_default() > ordinal && terminal(turn))
        .count();
    Ok(match str_field(&boundary["nativeTurnRef"], "nativeId") {
        Some(native) => (Some(native.to_owned()), 0),
        None => (None, rollback),
    })
}

/// `thread/fork` (unarchiving the source when Codex archived it), then the revert a boundary
/// without a native turn id needs. Returns the forked thread.
pub(crate) async fn fork_thread(
    client: &AcpClient,
    params: Value,
    rollback: usize,
    provider_turn_id: Option<&str>,
) -> Result<Value, ProviderError> {
    let source = str_field(&params, "threadId")
        .unwrap_or_default()
        .to_owned();
    let forked = match client.request("thread/fork", params.clone()).await {
        Err(super::acp::AcpError::Rpc { message, .. }) if is_archived_error(&message) => {
            client
                .request("thread/unarchive", json!({"threadId": source}))
                .await?;
            client.request("thread/fork", params).await?
        }
        other => other?,
    };
    if rollback == 0 {
        return Ok(forked["thread"].clone());
    }
    let fork_id = str_field(&forked["thread"], "id")
        .unwrap_or_default()
        .to_owned();
    let read = client
        .request(
            "thread/read",
            json!({"threadId": fork_id, "includeTurns": false}),
        )
        .await?;
    if read["thread"]["historyMode"] != "paginated" {
        return Err(failed(format!(
            "Cannot fork Codex thread {source} at provider turn {}: the source turn has no native Codex turn reference, and the forked thread uses legacy history which Codex 0.156 cannot revert.",
            provider_turn_id.unwrap_or_default()
        )));
    }
    Ok(revert_count(client, &fork_id, rollback).await?["thread"].clone())
}

/// `/\bsession \S+ is archived\b|\bcodex unarchive\b/i`.
pub(super) fn is_archived_error(message: &str) -> bool {
    let lower = message.to_lowercase();
    if lower.contains("codex unarchive") {
        return true;
    }
    lower.split("session ").skip(1).any(|rest| {
        let mut words = rest.split_whitespace();
        words.next().is_some()
            && words.next() == Some("is")
            && words.next().is_some_and(|w| w.starts_with("archived"))
    })
}

/// `revertCodexThreadFromKnownTurns`: rewinds from the oldest recorded turn Codex still has.
async fn revert_from_known_turns(
    client: &AcpClient,
    thread_id: &str,
    native_turn_ids: &[String],
) -> Result<Value, ProviderError> {
    let mut remaining: HashSet<&str> = native_turn_ids.iter().map(String::as_str).collect();
    let mut before: Option<String> = None;
    let mut cursor = Value::Null;
    let mut visited = HashSet::new();
    while !remaining.is_empty() {
        if !visited.insert(cursor.to_string()) {
            return Err(repeated_cursor());
        }
        let page = turns_page(client, thread_id, &cursor, 100).await?;
        for turn in page["data"].as_array().into_iter().flatten() {
            let id = str_field(turn, "id").unwrap_or_default();
            if remaining.remove(id) {
                before = Some(id.to_owned());
            }
        }
        cursor = page["nextCursor"].clone();
        if cursor.is_null() {
            break;
        }
    }
    revert_before(client, thread_id, before).await
}

/// `rollbackThread`: the provider thread snapshot the rewind leaves.
pub(crate) async fn rollback_thread(
    providers: &Arc<Providers>,
    rewind: Rewind<'_>,
) -> Result<Value, ProviderError> {
    let provider_thread = rewind.provider_thread;
    let instance_id = str_field(provider_thread, "providerInstanceId").unwrap_or_default();
    let session =
        super::codex::open_session(
        providers,
        rewind.thread_id,
        instance_id,
        rewind.cwd,
        rewind.model,
    )
    .await?;
    let native = str_field(&provider_thread["nativeThreadRef"], "nativeId")
        .ok_or_else(|| {
            failed(format!(
                "Provider thread {} has no native Codex thread.",
                str_field(provider_thread, "id").unwrap_or_default()
            ))
        })?
        .to_owned();
    let turns = rollback_turns(&rewind)?;
    let head = rewind
        .target_turn
        .map_or(Value::Null, |turn| turn["nativeTurnRef"].clone());
    let mut snapshot = provider_thread.clone();
    snapshot["nativeConversationHeadRef"] = head.clone();
    snapshot["status"] = json!("idle");
    if turns.is_empty() {
        return Ok(snapshot);
    }
    let kept = str_field(&head, "nativeId").map(str::to_owned);
    let native_turn_ids: Vec<String> = turns
        .iter()
        .filter_map(|turn| str_field(&turn["nativeTurnRef"], "nativeId").map(str::to_owned))
        .collect();
    if kept.is_none() && native_turn_ids.is_empty() {
        return Err(failed(format!(
            "Cannot roll back Codex thread {native}: no recorded native turn IDs are available for the turns being removed."
        )));
    }
    session.stop_subagents(providers.engine(), &native).await?;
    let client = session.client();
    let read = client
        .request(
            "thread/read",
            json!({"threadId": native, "includeTurns": false}),
        )
        .await?;
    if read["thread"]["historyMode"] != "paginated" {
        return Err(failed(format!(
            "Cannot roll back Codex thread {native}: the thread uses legacy history, which Codex 0.156 cannot revert."
        )));
    }
    // thread/revert needs the thread loaded in this app-server; it resumes with its saved settings.
    if read["thread"]["status"]["type"] == "notLoaded" {
        session
            .resume_for_rewind(
                providers,
                rewind.thread_id,
                &native,
                str_field(&read["thread"], "cwd"),
            )
            .await?;
    }
    let response = match &kept {
        Some(kept) => revert_after_turn(&client, &native, kept, turns.len()).await?,
        None => revert_from_known_turns(&client, &native, &native_turn_ids).await?,
    };
    session.forget_usage(&native);
    snapshot["nativeThreadRef"] = json!({
        "driver": "codex",
        "nativeId": response["thread"]["id"],
        "strength": "strong",
    });
    snapshot["updatedAt"] = json!(super::codex_adapter::codex_timestamp(
        response["thread"]["updatedAt"].as_i64()
    ));
    Ok(snapshot)
}
