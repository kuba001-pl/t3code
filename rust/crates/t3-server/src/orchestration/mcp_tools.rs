//! The slice of `resolveT3McpToolId` (`packages/shared/src/t3McpToolPresentation.ts`) the read
//! side needs: recognizing the T3 tools whose calls change shell state or wire budgets.

use std::sync::LazyLock;

use regex::Regex;

/// T3 tools the read side asks about. All of them are in `T3_MCP_TOOLS`.
const KNOWN_TOOLS: [&str; 5] = [
    "t3_thread_read",
    "t3_thread_wait",
    "delegate_task",
    "pull_request_merge",
    "html_render",
];

const SERVER_ALIASES: [&str; 5] = [
    "t3-code",
    "t3_code",
    "t3code",
    "t3-code-direct",
    "t3_code_direct",
];

static COMPLETE_SUFFIX: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)\s+(?:complete|completed)\s*$").expect("valid regex"));
static MCP_NAME: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)^mcp__(.+?)__(.+)$").expect("valid regex"));
static NAMESPACE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)^(t3[-_]code[-_]direct|t3-code|t3_code|t3code)(?:[.:/]|\s*·\s*)(.+)$")
        .expect("valid regex")
});
static PREFIXED: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)^(?:mcp[-_]{1,2})?t3[-_ ]?code(?:__|[-_.:/ ])(.+)$").expect("valid regex")
});

/// The T3 tool a provider's tool name refers to, if it is one of [`KNOWN_TOOLS`].
pub fn resolve_t3_tool(tool_name: Option<&str>) -> Option<&'static str> {
    resolve_t3_tool_among(tool_name, &KNOWN_TOOLS)
}

/// The tool among `tools` a provider's tool name refers to.
pub fn resolve_t3_tool_among<'a>(tool_name: Option<&str>, tools: &[&'a str]) -> Option<&'a str> {
    let label = COMPLETE_SUFFIX.replace(tool_name?, "");
    let label = label.trim();
    let known = |name: &str| tools.iter().copied().find(|tool| *tool == name);
    if let Some(captures) = MCP_NAME.captures(label) {
        let server = captures.get(1)?.as_str().to_lowercase();
        return SERVER_ALIASES
            .contains(&server.as_str())
            .then(|| known(captures.get(2)?.as_str()))?;
    }
    if let Some(captures) = NAMESPACE.captures(label) {
        return known(captures.get(2)?.as_str());
    }
    let candidate = PREFIXED
        .captures(label)
        .and_then(|captures| captures.get(1))
        .map_or(label, |m| m.as_str());
    if let Some(tool) = known(candidate) {
        return Some(tool);
    }
    if !label.to_lowercase().starts_with("t3-code-") {
        return None;
    }
    tools
        .iter()
        .copied()
        .filter(|tool| label.ends_with(&format!("_{tool}")))
        .max_by_key(|tool| tool.len())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_provider_spellings() {
        assert_eq!(
            resolve_t3_tool(Some("t3-code-thread_1_html_render")),
            Some("html_render")
        );
        assert_eq!(
            resolve_t3_tool(Some("mcp__t3-code__t3_thread_wait")),
            Some("t3_thread_wait")
        );
        assert_eq!(
            resolve_t3_tool(Some("t3-code/delegate_task")),
            Some("delegate_task")
        );
        assert_eq!(
            resolve_t3_tool(Some("t3_thread_read completed")),
            Some("t3_thread_read")
        );
        assert_eq!(resolve_t3_tool(Some("mcp__other__t3_thread_wait")), None);
        assert_eq!(resolve_t3_tool(Some("bash")), None);
        assert_eq!(resolve_t3_tool(None), None);
    }
}
