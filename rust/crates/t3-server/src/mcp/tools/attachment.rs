//! The attachment toolkit (`toolkits/attachment/handlers.ts`): `t3_attachment_prepare_upload`,
//! `t3_attachment_discard` and `t3_thread_send_attachments`.

use std::collections::HashMap;
use std::sync::{LazyLock, Mutex};

use serde_json::{Value, json};

use super::writes;
use super::{failure, ok};
use crate::SharedState;
use crate::mcp::{Caller, ToolResult};
use crate::orchestration::str_field;

/// The 24-hour sweep starts at upload completion, possibly one upload-URL lifetime after issue.
const OWNER_TTL_MS: i64 = 24 * 60 * 60 * 1000 + crate::host::assets::upload::UPLOAD_URL_TTL_MS;

/// `PendingUploadOwners`: who prepared each pending upload, by attachment id.
static OWNERS: LazyLock<Mutex<HashMap<String, (String, i64)>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

fn owners() -> std::sync::MutexGuard<'static, HashMap<String, (String, i64)>> {
    OWNERS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// `pendingUploadOwner`: the calling thread, else the client's request namespace.
fn upload_owner(caller: &Caller) -> String {
    caller
        .thread
        .as_ref()
        .map_or_else(|| caller.request_namespace(), |t| t.thread_id.clone())
}

pub async fn prepare_upload(state: &SharedState, caller: &Caller, args: &Value) -> ToolResult {
    writes::orchestrating_caller(state, caller).await?;
    let input = args["upload"].clone();
    let now = crate::time::now_ms();
    let issued = {
        let state = state.clone();
        tokio::task::spawn_blocking(move || crate::host::assets::upload::issue(&state, &input, now))
            .await
            .map_err(|_| super::access::unavailable())?
            .map_err(|_| super::access::unavailable())?
    };
    let id = str_field(&issued, "attachmentId")
        .unwrap_or_default()
        .to_owned();
    {
        let mut owners = owners();
        owners.retain(|_, (_, issued_at)| now - *issued_at <= OWNER_TTL_MS);
        owners.insert(id, (upload_owner(caller), now));
    }
    let mut result = issued;
    if let Some(origin) = &caller.origin {
        let relative = str_field(&result, "relativeUrl")
            .unwrap_or_default()
            .to_owned();
        result["uploadUrl"] = json!(format!("{origin}{relative}"));
    }
    ok(result)
}

pub async fn discard(state: &SharedState, caller: &Caller, args: &Value) -> ToolResult {
    writes::orchestrating_caller(state, caller).await?;
    let id = str_field(args, "attachmentId")
        .unwrap_or_default()
        .to_owned();
    let owner = upload_owner(caller);
    if owners().get(&id).map(|(o, _)| o) != Some(&owner) {
        return Err(failure(
            "invalid_request",
            "Only the caller that prepared a pending upload can discard it.",
        ));
    }
    {
        let state = state.clone();
        let id = id.clone();
        let _ = tokio::task::spawn_blocking(move || {
            crate::host::assets::upload::delete_pending(&state, &id);
        })
        .await;
    }
    owners().remove(&id);
    ok(json!({}))
}

/// `resolveAttachmentReferences`: pending uploads, or attachments the thread already holds.
fn resolve_references(requested: &[Value], stored: &[Value]) -> Result<Vec<Value>, Value> {
    requested
        .iter()
        .map(|attachment| {
            if crate::host::assets::claims::is_pending_upload(attachment) {
                return Ok(attachment.clone());
            }
            stored
                .iter()
                .find(|owned| owned["id"] == attachment["id"])
                .cloned()
                .ok_or_else(|| {
                    failure(
                        "invalid_request",
                        "Attachments must be pending uploads or already belong to the target thread.",
                    )
                })
        })
        .collect()
}

/// `t3_thread_send_attachments`: claims the uploads and sends them as the caller's message.
#[allow(clippy::too_many_lines)]
pub async fn send(state: &SharedState, caller: &Caller, args: &Value) -> ToolResult {
    use super::access;
    use crate::host::assets::claims;
    let named = str_field(args, "threadId");
    access::writes_threads(state, caller, &[named]).await?;
    let context = access::read_caller(state, caller).await?;
    let thread_id = access::target_thread(&context, named)?;
    let target = access::shell(state, &thread_id)
        .await?
        .ok_or_else(|| access::thread_not_found(caller, "The thread was not found."))?;
    let caller_id = context
        .shell
        .as_ref()
        .and_then(|s| str_field(s, "id"))
        .map(str::to_owned);
    if target["lineage"]["relationshipToParent"] == "subagent"
        && target["creationSource"] == "provider"
    {
        let parent = target["lineage"]["parentThreadId"].as_str();
        let next = if parent.is_some() && parent == caller_id.as_deref() {
            " It is your own subagent: use your provider's subagent tool if it can still reach it."
                .to_owned()
        } else {
            parent.map_or(String::new(), |p| {
                format!(" To change its work, message its parent thread {p}.")
            })
        };
        return Err(failure(
            "thread_not_sendable",
            &format!(
                "Nothing was sent: thread {thread_id} is a subagent its provider runs, so it is read-only. Do not send to it again. t3_thread_read shows its work.{next}"
            ),
        ));
    }
    if !target["archivedAt"].is_null() {
        return Err(failure(
            "invalid_request",
            "Unarchive the target thread before sending attachments.",
        ));
    }
    let requested: Vec<Value> = args["attachments"].as_array().cloned().unwrap_or_default();
    let stored: Vec<Value> =
        if requested.iter().all(claims::is_pending_upload) {
            Vec::new()
        } else {
            super::send::rows(
            state,
            "SELECT payload_json FROM orchestration_v2_projection_messages WHERE thread_id = ?1",
            &thread_id,
        )
        .await?
        .iter()
        .flat_map(|message| message["attachments"].as_array().cloned().unwrap_or_default())
        .collect()
        };
    let attachments = resolve_references(&requested, &stored)?;
    let command_id = access::new_command_id();
    let message_id = command_id.clone();
    let dir = state.config.attachments_dir();
    let claimed = {
        let (dir, thread, attachments) = (dir.clone(), thread_id.clone(), attachments.clone());
        tokio::task::spawn_blocking(move || claims::claim_pending(&dir, &thread, &attachments))
            .await
            .map_err(|_| access::unavailable())?
            .map_err(|message| failure("orchestration_error", &message))?
    };
    let steerable = super::send::steerable_run(state, &thread_id).await?;
    let dispatch_mode = match &steerable {
        Some(run) => json!({"type": "steer_active", "targetRunId": run["id"]}),
        None => json!({"type": "start_immediately"}),
    };
    let mut command = json!({
        "type": "message.dispatch",
        "commandId": command_id,
        "threadId": thread_id,
        "messageId": message_id,
    });
    if let Some(sender) = &caller_id {
        command["senderThreadId"] = json!(sender);
    }
    command["text"] = json!(str_field(args, "message").unwrap_or_default());
    command["attachments"] = json!(claimed.attachments);
    command["dispatchMode"] = dispatch_mode;
    command["deliveryIntent"] = json!("auto");
    command["createdBy"] = json!("agent");
    command["creationSource"] = json!("mcp");
    if let Err(error) = state.orchestrator.dispatch_json(command).await {
        return Err(match error {
            crate::orchestration::engine::CommitError::Refused(refusal) => {
                claims::release(&claimed.paths);
                if refusal.0.is_empty() {
                    access::unavailable()
                } else {
                    failure(
                        "orchestration_error",
                        &refusal.0.chars().take(1000).collect::<String>(),
                    )
                }
            }
            _ => access::unavailable(),
        });
    }
    let message = super::send::rows(
        state,
        "SELECT payload_json FROM orchestration_v2_projection_messages WHERE message_id = ?1",
        &message_id,
    )
    .await?
    .pop()
    .unwrap_or_default();
    let mut kept: Vec<std::path::PathBuf> = Vec::new();
    for attachment in message["attachments"].as_array().into_iter().flatten() {
        if let Some(path) = claims::resolve_path(&dir, attachment) {
            let mut extract = path.as_os_str().to_owned();
            extract.push(".txt");
            kept.push(std::path::PathBuf::from(extract));
            kept.push(path);
        }
    }
    let unused: Vec<std::path::PathBuf> = claimed
        .paths
        .iter()
        .filter(|path| !kept.contains(path))
        .cloned()
        .collect();
    claims::release(&unused);
    let run_id = str_field(&message, "runId").unwrap_or_default().to_owned();
    let run = super::send::rows(
        state,
        "SELECT payload_json FROM orchestration_v2_projection_runs WHERE run_id = ?1",
        &run_id,
    )
    .await?
    .pop()
    .ok_or_else(access::unavailable)?;
    ok(json!({
        "threadId": thread_id,
        "messageId": message_id,
        "runId": run["id"],
        "status": run["status"],
    }))
}
