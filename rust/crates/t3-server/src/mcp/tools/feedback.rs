//! `t3_feedback` (`FeedbackService.submit`). Only the refusals before a report is built are ported;
//! storing, sending and the approval card are not.

use serde_json::Value;

use super::{access, failure};
use crate::SharedState;
use crate::mcp::{Caller, ToolResult};

/// `FEEDBACK_CLI_CLIENT_LABEL`: the client `t3 feedback` signs in as.
const CLI_CLIENT_LABEL: &str = "t3 feedback cli";

pub async fn submit(state: &SharedState, caller: &Caller, args: &Value) -> ToolResult {
    access::writing_caller(state, caller).await?;
    let user_requested = args["userRequested"] == true;
    let cli = caller
        .client
        .as_ref()
        .is_some_and(|client| client.label == CLI_CLIENT_LABEL);
    // `Store.allowedBy`.
    match caller.flags.agent_feedback.as_str() {
        "off" => {
            return Err(failure(
                "invalid_request",
                "Agent feedback is off. Turn it on in T3 Code under Settings > Labs, then try again.",
            ));
        }
        "on-request" if !user_requested => {
            return Err(failure(
                "invalid_request",
                if cli {
                    "Agent feedback is set to When I ask: ask your agent in a thread to send it, so you can approve what is sent."
                } else {
                    "Agent feedback is set to When I ask: send a report only when the user asks for one."
                },
            ));
        }
        _ => {}
    }
    if user_requested && caller.thread.is_none() {
        return Err(failure(
            "invalid_request",
            "A report the user asks for is shown to them for approval in their thread, and this call has no active thread turn, so nothing was sent.",
        ));
    }
    Err(failure(
        "orchestration_error",
        "t3_feedback is not available on this server yet.",
    ))
}
