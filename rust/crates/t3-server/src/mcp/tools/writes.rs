//! The `McpToolAccess` rules for tools that change the environment rather than a thread
//! (`writes`, `writesEnvironment`). Peer links never reach `/mcp` here, so `assertNotLinked`
//! has nothing to refuse.

use serde_json::Value;

use super::access::{self, Context};
use super::failure;
use crate::SharedState;
use crate::mcp::Caller;

const FULL_ACCESS_REQUIRED: &str = "Changing projects or environment settings needs a live full-access/default calling thread or a full-access client.";

/// `orchestratingCaller`: not a read-only client, a credential that may control threads, live.
pub async fn orchestrating_caller(state: &SharedState, caller: &Caller) -> Result<Context, Value> {
    access::refuse_read_only_client(caller)?;
    let context = access::read_caller(state, caller).await?;
    access::assert_live_caller(caller, &context)?;
    Ok(context)
}

/// `assertFullAccess`.
pub fn assert_full_access(context: &Context, message: &str) -> Result<(), Value> {
    if context.limits.runtime_mode == "full-access" && context.limits.interaction_mode == "default"
    {
        Ok(())
    } else {
        Err(failure("capability_denied", message))
    }
}

/// `writesEnvironment`'s check, run before the handler and again where it rechecks.
pub async fn environment_writer(state: &SharedState, caller: &Caller) -> Result<Context, Value> {
    let context = orchestrating_caller(state, caller).await?;
    assert_full_access(&context, FULL_ACCESS_REQUIRED)?;
    Ok(context)
}

/// `ThreadCommandExecutor.withLock` around an environment write made by a calling thread.
pub fn caller_lock(
    state: &SharedState,
    caller: &Caller,
) -> Option<std::sync::Arc<tokio::sync::Mutex<()>>> {
    caller
        .thread
        .as_ref()
        .map(|thread| state.orchestrator.engine.thread_lock(&thread.thread_id))
}
