//! `afterForwarding`: what this environment records about a call it ran in a linked one.

use serde_json::{Map, Value};

use super::{launch, ok};
use crate::SharedState;
use crate::mcp::{Caller, ToolResult};
use crate::peer::{delegation, forward};

fn without_group(thread: &mut Value) {
    if let Some(thread) = thread.as_object_mut() {
        thread.remove("group");
    }
}

pub async fn call(
    state: &SharedState,
    caller: &Caller,
    tool: &str,
    environment_id: &str,
    args: Map<String, Value>,
) -> ToolResult {
    let mut result = forward::route(state, caller, tool, environment_id, args.clone()).await?;
    match tool {
        "t3_thread_list" if !caller.flags.thread_groups => {
            if let Some(threads) = result.get_mut("threads").and_then(Value::as_array_mut) {
                threads.iter_mut().for_each(without_group);
            }
        }
        "t3_thread_read" if !caller.flags.thread_groups => {
            if let Some(thread) = result.get_mut("thread") {
                without_group(thread);
            }
        }
        "t3_thread_launch" => {
            launch::after_forwarded_launch(state, caller, environment_id, &args, &result).await;
        }
        // There the thread's parent is here, so only this side can make a follow-up a task.
        "t3_thread_send" => {
            return delegation::follow_up(state, caller, environment_id, &args, result).await;
        }
        _ => {}
    }
    ok(result)
}
