//! `t3_preview_list` / `t3_preview_close` (`mcp/toolkits/previewControls/handlers.ts`).

use serde_json::{Value, json};

use super::{access, ok};
use crate::SharedState;
use crate::mcp::{Caller, ThreadCaller, ToolResult};

/// `requireThreadMcpCapability("preview")`.
pub(super) fn own_thread<'a>(
    state: &SharedState,
    caller: &'a Caller,
) -> Result<&'a ThreadCaller, Value> {
    caller
        .thread
        .as_ref()
        .filter(|_| caller.has_capability("preview"))
        .ok_or_else(|| access::missing_capability(state, caller, "preview"))
}

pub async fn list(state: &SharedState, caller: &Caller, args: &Value) -> ToolResult {
    super::delegate::thread_caller(caller, "This tool")?;
    access::load_caller(state, caller).await?;
    let thread = own_thread(state, caller)?;
    let mut listed = state.host.previews.list(&thread.thread_id);
    let sessions = listed["sessions"].as_array().cloned().unwrap_or_default();
    let number = |key: &str| args[key].as_u64().and_then(|n| usize::try_from(n).ok());
    let start = number("cursor").unwrap_or(0);
    let end = start.saturating_add(number("limit").unwrap_or(20));
    let page: Vec<&Value> = sessions.iter().take(end).skip(start).collect();
    listed["nextCursor"] = if end < sessions.len() {
        json!(end)
    } else {
        Value::Null
    };
    listed["sessions"] = json!(page);
    ok(listed)
}

pub async fn close(state: &SharedState, caller: &Caller, args: &Value) -> ToolResult {
    super::delegate::acts_as_caller(state, caller).await?;
    let thread = own_thread(state, caller)?;
    let tab = args["tabId"].as_str().unwrap_or_default();
    let listed = state.host.previews.list(&thread.thread_id);
    let in_browser = listed["sessions"].as_array().is_some_and(|sessions| {
        sessions
            .iter()
            .any(|session| session["tabId"] == tab && session["runtime"] == "server")
    });
    if in_browser {
        super::preview::close(state, caller, tab).await?;
    } else {
        state
            .host
            .browser
            .close_tabs(&thread.thread_id, Some(tab))
            .await;
    }
    ok(json!({}))
}
