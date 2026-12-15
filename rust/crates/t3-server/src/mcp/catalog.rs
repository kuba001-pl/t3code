//! Every tool T3's `/mcp` server registers (`McpHttpServer.layerTools` + `layerToolSearch`), in
//! its registration order, exactly as its `tools/list` puts them on the wire. Each entry carries
//! the name of the tool's `McpSchema.EnabledWhen` predicate (`McpInvocationContext.ts`).
//!
//! `catalog.json` is generated from the TS server, not written by hand: the names, descriptions
//! and schemas are evaluated model-facing text. Regenerate it with the dump script kept with the
//! MCP parity evidence (`.agent-work/evidence/mcp-orchestrator/tools/`), merged with live
//! `tools/list` captures.

use std::sync::LazyLock;

use serde_json::Value;

use super::Caller;

/// `McpSchema.EnabledWhen`: who is offered (and may call) a tool.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EnabledWhen {
    Always,
    HiddenFromOutsideClients,
    HiddenWithoutBackgroundWait,
    HiddenFromThreads,
    HiddenFromSubagents,
    LinkedCallersOnly,
    HiddenWhileLinksOff,
    HiddenWhileThreadGroupsOff,
    HiddenWhileFeedbackOff,
    HiddenWithoutForge,
}

impl EnabledWhen {
    fn parse(name: Option<&str>) -> Self {
        match name {
            None => Self::Always,
            Some("hiddenFromOutsideClients") => Self::HiddenFromOutsideClients,
            Some("hiddenWithoutBackgroundWait") => Self::HiddenWithoutBackgroundWait,
            Some("hiddenFromThreads") => Self::HiddenFromThreads,
            Some("hiddenFromSubagents") => Self::HiddenFromSubagents,
            Some("linkedCallersOnly") => Self::LinkedCallersOnly,
            Some("hiddenWhileLinksOff") => Self::HiddenWhileLinksOff,
            Some("hiddenWhileThreadGroupsOff") => Self::HiddenWhileThreadGroupsOff,
            Some("hiddenWhileFeedbackOff") => Self::HiddenWhileFeedbackOff,
            Some("hiddenWithoutForge") => Self::HiddenWithoutForge,
            Some(other) => panic!("catalog.json names an unknown EnabledWhen: {other}"),
        }
    }

    pub fn admits(self, caller: &Caller) -> bool {
        match self {
            Self::Always => true,
            Self::HiddenFromOutsideClients => caller.thread.is_some(),
            Self::HiddenWithoutBackgroundWait => {
                caller.thread.is_some() && caller.has_capability("background-wait")
            }
            Self::HiddenFromThreads => caller.thread.is_none(),
            Self::HiddenFromSubagents => !caller.thread.as_ref().is_some_and(|t| t.subagent),
            Self::LinkedCallersOnly => caller.client.as_ref().is_some_and(|c| c.linked),
            Self::HiddenWhileLinksOff => caller.flags.linked_environments,
            Self::HiddenWhileThreadGroupsOff => caller.flags.thread_groups,
            Self::HiddenWhileFeedbackOff => caller.flags.agent_feedback != "off",
            Self::HiddenWithoutForge => caller.flags.forge != Some(false),
        }
    }
}

pub struct CatalogTool {
    pub name: String,
    pub enabled_when: EnabledWhen,
    /// The tool as `tools/list` advertises it.
    pub tool: Value,
    pub read_only: bool,
}

pub static CATALOG: LazyLock<Vec<CatalogTool>> = LazyLock::new(|| {
    let entries: Vec<Value> =
        serde_json::from_str(include_str!("catalog.json")).expect("catalog.json is valid JSON");
    entries
        .into_iter()
        .map(|mut entry| {
            let tool = entry["tool"].take();
            CatalogTool {
                name: tool["name"].as_str().unwrap_or_default().to_owned(),
                enabled_when: EnabledWhen::parse(entry["enabledWhen"].as_str()),
                read_only: tool["annotations"]["readOnlyHint"] == true,
                tool,
            }
        })
        .collect()
});

pub fn find(name: &str) -> Option<&'static CatalogTool> {
    CATALOG.iter().find(|tool| tool.name == name)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn holds_every_ts_tool_once() {
        assert_eq!(CATALOG.len(), 102);
        let mut names: Vec<&str> = CATALOG.iter().map(|tool| tool.name.as_str()).collect();
        names.sort_unstable();
        names.dedup();
        assert_eq!(names.len(), 102);
        assert_eq!(
            find("delegate_task").map(|t| t.enabled_when),
            Some(EnabledWhen::HiddenFromOutsideClients)
        );
    }
}
