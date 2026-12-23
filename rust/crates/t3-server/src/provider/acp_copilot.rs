//! GitHub Copilot over ACP (`copilotAcp.ts`). Its opt-in feed of session events names the subagent
//! a chunk belongs to, what a flattened tool call really is, and when the agent went idle.

use std::collections::HashMap;

use serde_json::{Value, json};

use super::acp::{AcpError, Inbound};
use super::acp_subagents::SubagentUpdate;
use super::acp_tools::ToolState;
use crate::orchestration::str_field;

const META: &str = "github.com/copilot";
const EVENT: &str = "github.com/copilot/sessionEvent";
/// What an event means for the running turn, passed on to it in the order it arrived.
pub const FOREGROUND: &str = "_t3/copilot/foreground";
pub const SUBAGENT_ENDED: &str = "_t3/copilot/subagentEnded";

/// `copilotClientCapabilitiesMeta`.
pub fn capabilities_meta() -> Value {
    json!({META: {"events": [
        "subagent.started",
        "subagent.completed",
        "subagent.failed",
        "assistant.message_delta",
        "assistant.reasoning_delta",
        "session.compaction_complete",
        "assistant.turn_start",
        "assistant.idle",
        "tool.execution_start",
    ]}})
}

/// `isCopilotLostSessionError`: every later prompt fails the same way until the process is replaced.
pub fn lost_session(error: &AcpError) -> bool {
    let AcpError::Rpc {
        code: -32603,
        message,
        data,
    } = error
    else {
        return false;
    };
    [Some(message.as_str()), data["details"].as_str()]
        .into_iter()
        .flatten()
        .any(|text| {
            text.contains("session event delivery failed: session not found: ")
                || text.contains(
                    "session lock unavailable during is_session_generation_current: acquisition timed out",
                )
        })
}

fn child_session(task: &str) -> String {
    format!("copilot-task:{task}")
}

struct Delta {
    thought: bool,
    text: String,
    task: Option<String>,
}

enum Identity {
    Mcp { server: String, tool: String },
    Search,
}

/// `makeCopilotSubagentRouting`, for the one session of an agent process.
#[derive(Default)]
pub struct Routing {
    delta: Option<Delta>,
    task_by_agent: HashMap<String, String>,
    identity_by_call: HashMap<String, Identity>,
}

pub enum Routed {
    Message(Inbound),
    Compacted,
    Nothing,
}

impl Routing {
    pub fn route(&mut self, root: &str, message: Inbound) -> Routed {
        match message {
            Inbound::Notification { method, params } if method == EVENT => {
                if str_field(&params, "sessionId") == Some(root) {
                    self.on_event(&params)
                } else {
                    Routed::Nothing
                }
            }
            Inbound::Notification { method, mut params } if method == "session/update" => {
                if str_field(&params, "sessionId") == Some(root)
                    && let Some(task) = self.identify(&mut params["update"])
                {
                    params["sessionId"] = json!(child_session(&task));
                }
                Routed::Message(Inbound::Notification { method, params })
            }
            message => Routed::Message(message),
        }
    }

    fn on_event(&mut self, event: &Value) -> Routed {
        let data = &event["data"];
        let agent = str_field(event, "agentId");
        let tell = |method: &str, params: Value| {
            Routed::Message(Inbound::Notification {
                method: method.to_owned(),
                params,
            })
        };
        match str_field(event, "type").unwrap_or_default() {
            kind @ ("assistant.message_delta" | "assistant.reasoning_delta") => {
                if let Some(text) = str_field(data, "deltaContent") {
                    // Copilot 1.0.114+ names a subagent's deltas only by its agent id.
                    let task = str_field(data, "parentToolCallId")
                        .map(str::to_owned)
                        .or_else(|| self.task_by_agent.get(agent?).cloned());
                    self.delta = Some(Delta {
                        thought: kind == "assistant.reasoning_delta",
                        text: text.to_owned(),
                        task,
                    });
                }
            }
            "subagent.started" => {
                if let (Some(agent), Some(task)) = (agent, str_field(data, "toolCallId")) {
                    self.task_by_agent.insert(agent.to_owned(), task.to_owned());
                }
            }
            "tool.execution_start" => {
                let text = |key: &str| str_field(data, key).unwrap_or_default().trim();
                let (server, tool) = (text("mcpServerName"), text("mcpToolName"));
                let identity = if !server.is_empty() && !tool.is_empty() {
                    Identity::Mcp {
                        server: server.to_owned(),
                        tool: tool.to_owned(),
                    }
                } else if matches!(str_field(data, "toolName"), Some("glob" | "grep" | "rg")) {
                    Identity::Search
                } else {
                    return Routed::Nothing;
                };
                if let Some(call) = str_field(data, "toolCallId") {
                    self.identity_by_call.insert(call.to_owned(), identity);
                }
            }
            kind @ ("subagent.completed" | "subagent.failed") => {
                if let Some(agent) = agent {
                    self.task_by_agent.remove(agent);
                }
                // Background tasks end only here; their tool call settles at launch.
                if let Some(task) = str_field(data, "toolCallId") {
                    return tell(
                        SUBAGENT_ENDED,
                        json!({"sessionId": child_session(task), "result": str_field(data, "error"),
                            "status": if kind == "subagent.failed" {"failed"} else {"completed"}}),
                    );
                }
            }
            // An agent id marks a subagent's own compaction; older builds report no `outcome`.
            "session.compaction_complete"
                if agent.is_none()
                    && data["success"] == true
                    && data
                        .get("outcome")
                        .is_none_or(|outcome| outcome == "applied") =>
            {
                return Routed::Compacted;
            }
            kind @ ("assistant.turn_start" | "assistant.idle")
                if agent.is_none() && data["aborted"] != true =>
            {
                return tell(FOREGROUND, json!({"working": kind != "assistant.idle"}));
            }
            _ => {}
        }
        Routed::Nothing
    }

    /// `normalizeSessionUpdate`: names what the update is, and returns the task it belongs to.
    fn identify(&mut self, update: &mut Value) -> Option<String> {
        match str_field(update, "sessionUpdate")? {
            kind @ ("agent_message_chunk" | "agent_thought_chunk") => {
                let thought = kind == "agent_thought_chunk";
                self.delta
                    .take()
                    .filter(|delta| {
                        delta.thought == thought
                            && update["content"]["type"] == "text"
                            && update["content"]["text"] == delta.text.as_str()
                    })?
                    .task
            }
            "tool_call" | "tool_call_update" => {
                let task = update["_meta"][META]["agentId"]
                    .as_str()
                    .and_then(|agent| self.task_by_agent.get(agent).cloned());
                let call = str_field(update, "toolCallId")?.to_owned();
                match self.identity_by_call.get(&call) {
                    Some(Identity::Search) => update["kind"] = json!("search"),
                    Some(Identity::Mcp { server, tool }) => {
                        update["_meta"]["serverId"] = json!(server);
                        update["_meta"]["toolName"] = json!(tool);
                    }
                    None => {}
                }
                if matches!(str_field(update, "status"), Some("completed" | "failed")) {
                    self.identity_by_call.remove(&call);
                }
                task
            }
            _ => None,
        }
    }
}

/// `extractCopilotSubagentUpdate`.
pub fn subagent_update(tool: &ToolState) -> Option<SubagentUpdate> {
    let input = tool.data.get("rawInput")?;
    str_field(input, "agent_type")?;
    let status = match tool.status {
        Some("failed") => "failed",
        Some("completed") if input["mode"] != "background" => "completed",
        _ => "running",
    };
    Some(SubagentUpdate {
        task_id: tool.id.clone(),
        child_session_id: Some(child_session(&tool.id)),
        prompt: str_field(input, "prompt")?.to_owned(),
        title: str_field(input, "description").map(str::to_owned),
        model: str_field(input, "model").map(str::to_owned),
        status,
        result: tool
            .data
            .get("rawOutput")
            .filter(|_| status != "running")
            .and_then(|output| str_field(output, "content"))
            .map(str::to_owned),
    })
}
