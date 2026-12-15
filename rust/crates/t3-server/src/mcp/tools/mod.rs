//! The orchestration toolkits (`apps/server/src/mcp/toolkits/*/handlers.ts`): what a tool call
//! does once `/mcp` has admitted the caller and checked its arguments.

use futures_util::FutureExt as _;
use futures_util::future::BoxFuture;
use serde_json::{Value, json};

use super::{Caller, ToolOutput, ToolResult, Toolkit};
use crate::SharedState;

/// State the toolkits keep between calls.
#[derive(Default)]
pub struct ToolState {}

pub const TOOLKIT: Toolkit = Toolkit {
    tools: Vec::new,
    enabled: |_| true,
    call,
};

/// `OrchestratorMcpFailure`.
pub fn failure(code: &str, message: &str) -> Value {
    json!({"_tag": "OrchestratorMcpFailure", "code": code, "message": message})
}

#[allow(dead_code)]
pub(crate) fn ok(value: Value) -> ToolResult {
    Ok(ToolOutput::Json(value))
}

fn call<'a>(
    state: &'a SharedState,
    caller: &'a Caller,
    name: &'a str,
    args: Value,
) -> BoxFuture<'a, Option<ToolResult>> {
    async move {
        let _ = (state, caller, name, &args);
        None
    }
    .boxed()
}
