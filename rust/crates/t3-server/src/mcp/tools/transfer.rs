//! `t3_thread_transfer` (`toolkits/thread/handlers.ts`): fork a thread, merge it back into a
//! related one, or list its context transfers.

use serde_json::{Value, json};

use super::access::{self, unavailable};
use super::{failure, ok};
use crate::SharedState;
use crate::mcp::{Caller, ToolResult};
use crate::orchestration::str_field;

/// `readThread`: the caller's context and the target's live shell.
async fn read_thread(
    state: &SharedState,
    caller: &Caller,
    thread_id: Option<&str>,
) -> Result<Value, Value> {
    let context = access::read_caller(state, caller).await?;
    let target = access::target_thread(&context, thread_id)?;
    match access::shell(state, &target).await? {
        Some(shell) => Ok(shell),
        None => Err(access::thread_not_found(
            caller,
            "The thread was not found.",
        )),
    }
}

/// `threads.dispatch` mapped by `dispatchFailure`.
async fn dispatch(state: &SharedState, command: Value) -> Result<i64, Value> {
    match state.orchestrator.dispatch_json(command).await {
        Ok(at) => Ok(at),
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

pub async fn transfer(state: &SharedState, caller: &Caller, args: &Value) -> ToolResult {
    let thread_id = str_field(args, "threadId");
    if str_field(args, "action") == Some("status") {
        let shell = read_thread(state, caller, thread_id).await?;
        let id = str_field(&shell, "id").unwrap_or_default().to_owned();
        let transfers = state
            .read(move |connection| {
                let mut statement = connection.prepare(
                    "SELECT payload_json FROM orchestration_v2_projection_context_transfers
                     WHERE (source_thread_id = ?1 OR target_thread_id = ?1) ORDER BY rowid ASC",
                )?;
                let rows = statement.query_map([&id], |row| row.get::<_, String>(0))?;
                rows.map(|text| crate::orchestration::parse_payload(&text?))
                    .collect::<rusqlite::Result<Vec<Value>>>()
            })
            .await
            .map_err(|_| unavailable())?;
        let transfers: Vec<Value> = transfers
            .iter()
            .map(|t| {
                json!({
                    "id": t["id"],
                    "sourceThreadId": t["sourceThreadId"],
                    "targetThreadId": t["targetThreadId"],
                    "status": t["status"],
                })
            })
            .collect();
        return ok(json!({ "transfers": transfers }));
    }
    let named_target = str_field(args, "targetThreadId");
    access::writes_threads(state, caller, &[thread_id, named_target]).await?;
    let source_point = args
        .get("sourcePoint")
        .cloned()
        .unwrap_or_else(|| json!({"type": "latest_stable"}));
    let shell = read_thread(state, caller, thread_id).await?;
    let source_id = shell["id"].clone();
    let command_id = access::new_command_id();
    if str_field(args, "action") == Some("merge_back") {
        let target = access::required(args, "targetThreadId")?
            .as_str()
            .unwrap_or_default()
            .to_owned();
        read_thread(state, caller, Some(&target)).await?;
        let sequence = dispatch(
            state,
            json!({
                "type": "thread.merge_back",
                "commandId": command_id,
                "sourceThreadId": source_id,
                "targetThreadId": target,
                "sourcePoint": source_point,
                "createdBy": "agent",
                "creationSource": "mcp",
            }),
        )
        .await?;
        return ok(json!({ "sequence": sequence, "targetThreadId": target }));
    }
    let target = format!("{command_id}:fork");
    let mut command = json!({
        "type": "thread.fork",
        "commandId": command_id,
        "sourceThreadId": source_id,
        "targetThreadId": target,
        "sourcePoint": source_point,
    });
    if let Some(title) = super::modes::first_line_title(str_field(args, "title")) {
        command["title"] = json!(title);
    }
    command["createdBy"] = json!("agent");
    command["creationSource"] = json!("mcp");
    let sequence = dispatch(state, command).await?;
    ok(json!({ "sequence": sequence, "targetThreadId": target }))
}
