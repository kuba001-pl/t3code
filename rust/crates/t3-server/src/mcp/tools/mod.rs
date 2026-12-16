//! The orchestration toolkits (`apps/server/src/mcp/toolkits/*/handlers.ts`): what a tool call
//! does once `/mcp` has admitted the caller and checked its arguments.

use futures_util::FutureExt as _;
use futures_util::future::BoxFuture;
use serde_json::{Value, json};

use super::{Caller, ToolOutput, ToolResult, Toolkit};
use crate::SharedState;

pub mod access;
pub mod capabilities;
pub mod create;
pub mod delegate;
pub mod launch;
pub mod modes;
pub mod organize;
pub mod project;
pub mod read;
pub mod search;
pub mod send;
pub mod threads;
pub mod worktree;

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
        let string = |key: &str| args.get(key).and_then(Value::as_str).map(str::to_owned);
        Some(match name {
            "tool_search" => search::search(state, caller, &string("query").unwrap_or_default()),
            "t3_thread_list" => threads::list(state, caller, &args).await,
            "t3_thread_read" => read::read(state, caller, &args).await,
            "t3_thread_launch" => launch::launch(state, caller, &args).await,
            "t3_project_list" => project::list(state, caller, &args).await,
            "t3_project_read" => project::read(state, caller, &args).await,
            "t3_thread_group" => threads::group(state, caller, &args).await,
            "send_to_user" => threads::send_to_user(state, caller, &args).await,
            "t3_worktree_list" => worktree::list(state, caller, &args).await,
            "t3_worktree_status" => worktree::status(state, caller).await,
            "orchestrator_capabilities" => capabilities::capabilities(state, caller, &args).await,
            "t3_pending_request" => threads::pending_request(state, caller, &args).await,
            "t3_queue" => threads::queue(state, caller, &args).await,
            "t3_thread_configure" => threads::configure(state, caller, &args).await,
            "t3_thread_interrupt" => threads::interrupt(state, caller, &args).await,
            "t3_thread_organize" => organize::organize(state, caller, &args).await,
            "t3_thread_update" => organize::update(state, caller, &args).await,
            "t3_thread_send" => send::send(state, caller, &args).await,
            "t3_thread_wait" => send::wait(state, caller, &args).await,
            "delegate_task" => delegate::delegate(state, caller, &args).await,
            "task_status" => delegate::status(state, caller, &args).await,
            "task_cancel" => delegate::cancel(state, caller, &args).await,
            "create_threads" => create::create(state, caller, &args).await,
            "t3_submit_output" => create::submit_output(state, caller, &args).await,
            _ => return None,
        })
    }
    .boxed()
}
