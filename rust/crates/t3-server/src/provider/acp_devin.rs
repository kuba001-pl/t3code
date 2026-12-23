//! What Devin adds to ACP (`packages/provider-acp-registry/src/server/devinAcp.ts`).

use std::path::Path;

use serde_json::{Value, json};

use super::acp_subagents::SubagentUpdate;
use super::acp_tools::ToolState;

/// `clientCapabilitiesMeta`.
pub fn capabilities_meta() -> Value {
    json!({"cognition.ai/subagentSupport": true, "cognition.ai/messageGrouping": true})
}

/// `normalizeDevinSessionUpdate`: a subagent's updates arrive on the root session under their
/// own agent id, and streamed text names its message in `_meta`.
pub fn normalize_update(params: &mut Value) {
    let update = &mut params["update"];
    let meta = &update["_meta"];
    let agent = meta["cognition.ai/subagent_context"]["parentAgentId"]
        .as_str()
        .filter(|agent| *agent != "root")
        .map(str::to_owned);
    let message = meta["cognition.ai/streamingMessageId"].clone();
    if message.is_string()
        && matches!(
            update["sessionUpdate"].as_str(),
            Some("agent_message_chunk" | "agent_thought_chunk")
        )
    {
        update["messageId"] = message;
    }
    if let Some(agent) = agent {
        params["sessionId"] = json!(agent);
    }
}

/// `normalizeDevinToolCall`.
pub fn normalize_tool(tool: &mut ToolState) {
    if tool
        .title
        .as_deref()
        .is_none_or(|title| title.is_empty() || title == "Tool")
        && let Some(name) = tool
            .data
            .get("meta")
            .and_then(|meta| meta["cognition.ai/inferenceToolName"].as_str())
    {
        tool.title = Some(name.to_owned());
    }
}

/// `extractDevinSubagentUpdate`.
pub fn subagent_update(tool: &ToolState) -> Option<SubagentUpdate> {
    let meta = tool.data.get("meta")?;
    let started = &meta["cognition.ai/subagent_started"];
    let completed = &meta["cognition.ai/subagent_completed"];
    let data = if completed.is_object() {
        completed
    } else {
        started
    };
    let agent = data["agentId"].as_str()?;
    let text = |value: &Value| value.as_str().map(str::to_owned);
    Some(SubagentUpdate {
        task_id: agent.to_owned(),
        child_session_id: Some(agent.to_owned()),
        prompt: text(&started["task"]).unwrap_or_default(),
        title: text(&started["title"]),
        model: text(&started["model"]),
        status: match (completed.is_object(), &completed["success"]) {
            (false, _) => "running",
            (true, Value::Bool(false)) => "failed",
            _ => "completed",
        },
        result: text(&completed["summary"]),
    })
}

/// `devinAnswerablePermissionOptions`: leaving plan mode offers several one-time choices, and T3
/// never answers with the one that turns approvals off.
pub fn answerable(option: &Value) -> bool {
    option["optionId"].as_str().map(str::trim) != Some("plan_bypass")
}

/// `rewriteDevinSkillMentions`: Devin runs a skill as `/name`; T3's composer writes `$name`.
pub fn skill_text(text: &str, caches_dir: &Path, instance_id: &str) -> String {
    let snapshot = super::status::cached_snapshot(caches_dir, instance_id).unwrap_or_default();
    let skills = snapshot["skills"].as_array().cloned().unwrap_or_default();
    super::cursor_skills::slash_mentions(text, |name| {
        skills.iter().any(|skill| skill["name"] == name)
    })
}
