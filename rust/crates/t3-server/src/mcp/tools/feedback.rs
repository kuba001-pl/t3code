//! `t3_feedback` (`FeedbackService.submit` through the feedback toolkit's handler).

use serde_json::Value;

use super::{failure, ok, writes};
use crate::SharedState;
use crate::feedback::CLI_CLIENT_LABEL;
use crate::mcp::{Caller, ToolResult};

pub async fn submit(state: &SharedState, caller: &Caller, args: &Value) -> ToolResult {
    writes::threadless_writer(state, caller).await?;
    let cli = caller
        .client
        .as_ref()
        .is_some_and(|client| client.label == CLI_CLIENT_LABEL);
    let thread_id = caller
        .thread
        .as_ref()
        .map(|thread| thread.thread_id.as_str());
    match crate::feedback::submit(state, args, cli, thread_id).await {
        Ok(result) => ok(result),
        Err(refused) => Err(failure(refused.code(), &refused.message())),
    }
}
