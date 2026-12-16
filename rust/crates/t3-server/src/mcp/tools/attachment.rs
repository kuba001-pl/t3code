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
const OWNER_TTL_MS: i64 =
    24 * 60 * 60 * 1000 + crate::host::assets::upload::UPLOAD_URL_TTL_MS;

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
        tokio::task::spawn_blocking(move || {
            crate::host::assets::upload::issue(&state, &input, now)
        })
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
            crate::host::assets::upload::delete_pending(&state, &id)
        })
        .await;
    }
    owners().remove(&id);
    ok(json!({}))
}
