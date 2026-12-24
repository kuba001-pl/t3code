//! MCP Apps: the `ui://` document an MCP tool shows, kept as an attachment beside the tool's output
//! (`McpAppSnapshot.ts`, `mcpApp.ts` and the Claude adapter's `captureClaudeMcpApp`).

use std::path::Path;
use std::sync::LazyLock;

use base64::Engine as _;
use regex::Regex;
use serde_json::{Map, Value, json};

use crate::host::assets::store;

/// `MCP_APP_OUTPUT_KEY`.
const OUTPUT_KEY: &str = "t3McpApp";
const RESOURCE_SCHEME: &str = "ui://";
const MIME_TYPE: &str = "text/html;profile=mcp-app";
const MAX_HTML_BYTES: usize = 5 * 1024 * 1024;
const MAX_URI_LENGTH: usize = 4096;
const MAX_DOMAINS: usize = 32;
const MAX_DOMAIN_LENGTH: usize = 256;

/// Only scheme-qualified origins with an optional subdomain wildcard, so no entry widens a policy.
static DOMAIN: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i-u)^(?:https?|wss?)://(?:\*\.)?[a-z0-9-]+(?:\.[a-z0-9-]+)*(?::[0-9]{1,5})?$")
        .expect("a valid pattern")
});
static DOCTYPE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)^\x{FEFF}?\s*<!doctype[^>]*>").expect("a valid pattern"));

/// `mcpAppToolResourceUri`: `_meta.ui.resourceUri`, or the deprecated flat key.
pub(crate) fn resource_uri(meta: &Value) -> Option<&str> {
    let nested = &meta["ui"]["resourceUri"];
    let uri = if nested.is_null() {
        &meta["ui/resourceUri"]
    } else {
        nested
    };
    uri.as_str()
        .filter(|uri| uri.len() <= MAX_URI_LENGTH && uri.starts_with(RESOURCE_SCHEME))
}

fn read_csp(value: &Value) -> Option<Value> {
    let csp: Map<String, Value> = [
        "connectDomains",
        "resourceDomains",
        "frameDomains",
        "baseUriDomains",
    ]
    .into_iter()
    .filter_map(|key| {
        let domains: Vec<Value> = value[key]
            .as_array()?
            .iter()
            .filter(|domain| {
                domain
                    .as_str()
                    .is_some_and(|text| text.len() <= MAX_DOMAIN_LENGTH && DOMAIN.is_match(text))
            })
            .take(MAX_DOMAINS)
            .cloned()
            .collect();
        (!domains.is_empty()).then(|| (key.to_owned(), Value::Array(domains)))
    })
    .collect();
    (!csp.is_empty()).then_some(Value::Object(csp))
}

fn read_permissions(value: &Value) -> Option<Value> {
    let permissions: Map<String, Value> = ["camera", "microphone", "geolocation", "clipboardWrite"]
        .into_iter()
        .filter(|key| value[*key].is_object())
        .map(|key| (key.to_owned(), json!({})))
        .collect();
    (!permissions.is_empty()).then_some(Value::Object(permissions))
}

/// `mcpAppContentSecurityPolicy`: undeclared origins stay blocked, T3's own included.
fn policy(csp: Option<&Value>) -> String {
    let domains = |key: &str| {
        csp.and_then(|csp| csp[key].as_array())
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .collect::<Vec<_>>()
            .join(" ")
    };
    let or_none = |domains: String| {
        if domains.is_empty() {
            "'none'".to_owned()
        } else {
            domains
        }
    };
    let resources = domains("resourceDomains");
    [
        "default-src 'none'".to_owned(),
        format!("script-src 'unsafe-inline' {resources}"),
        format!("style-src 'unsafe-inline' {resources}"),
        format!("img-src data: blob: {resources}"),
        format!("font-src data: {resources}"),
        format!("media-src data: blob: {resources}"),
        format!("connect-src {}", or_none(domains("connectDomains"))),
        format!("frame-src blob: {}", domains("frameDomains")),
        "object-src 'none'".to_owned(),
        format!("base-uri {}", or_none(domains("baseUriDomains"))),
        "form-action 'none'".to_owned(),
    ]
    .iter()
    .map(|directive| directive.trim())
    .collect::<Vec<_>>()
    .join("; ")
}

/// `injectMcpAppCsp`: after the doctype, which keeps standards mode.
fn with_policy(html: &str, csp: Option<&Value>) -> String {
    let content = policy(csp)
        .replace('&', "&amp;")
        .replace('"', "&quot;")
        .replace('<', "&lt;");
    let meta = format!("<meta http-equiv=\"Content-Security-Policy\" content=\"{content}\">");
    match DOCTYPE.find(html) {
        Some(doctype) => format!("{}{meta}{}", doctype.as_str(), &html[doctype.end()..]),
        None => format!("<!doctype html>{meta}{html}"),
    }
}

/// `readMcpAppDocument`: the app's document and its `_meta.ui`.
fn document(contents: &Value, uri: &str) -> Option<(String, Value)> {
    contents.as_array()?.iter().find_map(|content| {
        let mime: String = content["mimeType"]
            .as_str()?
            .split_whitespace()
            .collect::<String>()
            .to_lowercase();
        if (!content["uri"].is_null() && content["uri"] != uri) || mime != MIME_TYPE {
            return None;
        }
        let html = match (content["text"].as_str(), content["blob"].as_str()) {
            (Some(text), _) => text.to_owned(),
            (None, Some(blob)) => {
                let bytes = base64::engine::general_purpose::STANDARD
                    .decode(blob)
                    .ok()?;
                String::from_utf8_lossy(&bytes).into_owned()
            }
            (None, None) => return None,
        };
        (!html.trim().is_empty()).then(|| (html, content["_meta"]["ui"].clone()))
    })
}

/// `snapshotMcpApp`: writes the app's document and returns the reference its card reads.
pub(crate) fn snapshot(
    attachments: &Path,
    thread_id: &str,
    server: &str,
    tool: &str,
    uri: &str,
    contents: &Value,
) -> Option<Value> {
    let (html, ui) = document(contents, uri)?;
    if html.len() > MAX_HTML_BYTES {
        eprintln!("mcp app document exceeds the size limit: server={server} uri={uri}");
        return None;
    }
    // The `-html` suffix makes the asset route serve it as a sandboxed document.
    let id = store::create_id(thread_id, Some("html"))?;
    let path = store::resolve_relative(attachments, &format!("{id}.html"))?;
    let csp = read_csp(&ui["csp"]);
    let written = std::fs::create_dir_all(attachments)
        .and_then(|()| std::fs::write(&path, with_policy(&html, csp.as_ref())));
    if let Err(error) = written {
        eprintln!("mcp app document not written: {error}");
        let _ = std::fs::remove_file(&path);
        return None;
    }
    let mut reference = json!({"attachmentId": id, "server": server, "tool": tool,
        "resourceUri": uri});
    for (key, value) in [
        ("csp", csp),
        ("permissions", read_permissions(&ui["permissions"])),
        (
            "prefersBorder",
            Some(ui["prefersBorder"].clone()).filter(Value::is_boolean),
        ),
    ] {
        if let Some(value) = value {
            reference[key] = value;
        }
    }
    Some(reference)
}

/// The tool output that carries an app.
pub(crate) fn output(reference: Value, result: Value) -> Value {
    json!({OUTPUT_KEY: reference, "result": result})
}

/// `withoutForgedMcpApp`: only T3 writes app references, so a tool's own is put out of reach.
pub(crate) fn forged(output: &Value) -> bool {
    crate::orchestration::wire::compact_dynamic_tool_output(Some(output), None)
        .is_some_and(|compact| compact.get(OUTPUT_KEY).is_some())
}

fn name_part(name: &str) -> String {
    name.chars()
        .flat_map(|c| {
            let plain = c.is_ascii_alphanumeric() || c == '_' || c == '-';
            let units = if plain { 1 } else { c.len_utf16() };
            std::iter::repeat_n(if plain { c } else { '_' }, units)
        })
        .collect()
}

/// `claudeMcpToolPrefix`: Claude Code also collapses and trims `_` in `claude.ai ` names.
fn claude_prefix(server: &str) -> String {
    let part = name_part(server);
    if !server.starts_with("claude.ai ") {
        return format!("mcp__{part}__");
    }
    let words: Vec<&str> = part.split('_').filter(|word| !word.is_empty()).collect();
    format!("mcp__{}__", words.join("_"))
}

/// `findClaudeMcpTool`: the one connected server and tool Claude's tool name can mean.
pub(crate) fn claude_tool<'a>(servers: &'a [Value], name: &str) -> Option<(&'a str, &'a Value)> {
    let of = |server: &'a Value| server["name"].as_str().unwrap_or_default();
    let mut matches = servers
        .iter()
        .filter(|server| server["status"] == "connected")
        .flat_map(|server| {
            let prefix = claude_prefix(of(server));
            server["tools"]
                .as_array()
                .into_iter()
                .flatten()
                .filter(move |tool| {
                    let tool = tool["name"].as_str().unwrap_or_default();
                    name.strip_prefix(prefix.as_str()) == Some(name_part(tool).as_str())
                })
                .map(move |tool| (of(server), tool))
        });
    let found = matches.next()?;
    (matches.next().is_none() && !claude_overlaps(servers, found.0)).then_some(found)
}

/// `claudeMcpServerPrefixOverlaps`: Claude routes `mcp__a__b__tool` to server `a` even when `a__b`
/// is connected.
pub(crate) fn claude_overlaps(servers: &[Value], server: &str) -> bool {
    let prefix = claude_prefix(server);
    servers.iter().any(|one| {
        let name = one["name"].as_str().unwrap_or_default();
        let other = claude_prefix(name);
        name != server && (other.starts_with(&prefix) || prefix.starts_with(&other))
    })
}

/// `claudeMcpToolName`: Claude Code's name for a server's tool.
pub(crate) fn claude_tool_name(server: &str, tool: &str) -> String {
    format!("{}{}", claude_prefix(server), name_part(tool))
}

/// `claudeMcpCallToolResult`: MCP's own result shape; Claude flattens text `content` to a string.
pub(crate) fn claude_call_result(value: Option<&Value>) -> Value {
    let record = value.filter(|value| value.is_object());
    let content = match record.map_or(value, |record| record.get("content")) {
        Some(Value::String(text)) => json!([{"type": "text", "text": text}]),
        Some(Value::Array(content)) => json!(content),
        _ => json!([]),
    };
    let mut result = json!({"content": content});
    if let Some(record) = record {
        if let Some(structured) = record.get("structuredContent") {
            result["structuredContent"] = structured.clone();
        }
        if record["isError"] == true {
            result["isError"] = json!(true);
        }
        if let Some(meta) = record.get("_meta") {
            result["_meta"] = meta.clone();
        }
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_claude_tool_name_means_one_server() {
        let server = |name: &str, tool: &str| json!({"name": name, "status": "connected", "tools": [{"name": tool}]});
        let one = [server("shop.eu", "order now")];
        assert_eq!(
            claude_tool(&one, "mcp__shop_eu__order_now").map(|found| found.0),
            Some("shop.eu")
        );
        let nested = [server("a", "b__run"), server("a__b", "run")];
        assert!(claude_tool(&nested, "mcp__a__b__run").is_none());
    }

    #[test]
    fn an_app_cannot_widen_its_policy() {
        let csp =
            read_csp(&json!({"connectDomains": ["https://a.example", "*", "https:", "'self'"]}));
        let html = with_policy("<!DOCTYPE html><p>", csp.as_ref());
        assert!(html.starts_with("<!DOCTYPE html><meta http-equiv="));
        assert!(html.contains("connect-src https://a.example;"));
        assert!(html.contains("frame-src blob:;"));
    }
}
