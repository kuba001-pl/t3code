//! `mcpApps.*` (`McpAppRequests.ts`, `McpAppModelContext.ts`): what the app a tool call shows may
//! ask of its MCP server, and the note it keeps for the model.

use rusqlite::{Connection, OptionalExtension, params};
use serde_json::{Map, Value, json};

use super::{parse_payload, str_field};
use crate::SharedState;
use crate::provider::mcp_app::claude_tool_name;
use crate::provider::mcp_live::Failure;
use crate::rpc::Reply;
use crate::schema::{Presence::*, array, object, trimmed};
use crate::workspace::wire::{die, error_defect, fail, success, tagged_defect};

const MODEL_CONTEXT_MAX_BYTES: usize = 16 * 1024;
const MAX_DOMAINS: usize = 32;
const MAX_NAME_LENGTH: usize = 256;

/// Only scheme-qualified origins, with an optional subdomain wildcard, so no entry widens a policy.
fn is_domain(text: &str) -> bool {
    let Some((scheme, rest)) = text.split_once("://") else {
        return false;
    };
    let scheme = scheme.to_ascii_lowercase();
    if text.len() > MAX_NAME_LENGTH || !matches!(scheme.as_str(), "http" | "https" | "ws" | "wss") {
        return false;
    }
    let (host, port) = match rest.rsplit_once(':') {
        Some((host, port)) => (host, Some(port)),
        None => (rest, None),
    };
    port.is_none_or(|port| {
        (1..=5).contains(&port.len()) && port.bytes().all(|byte| byte.is_ascii_digit())
    }) && host
        .strip_prefix("*.")
        .unwrap_or(host)
        .split('.')
        .all(|label| {
            !label.is_empty()
                && label
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
        })
}

fn read_csp(value: &Value) -> Option<Value> {
    let mut csp = Map::new();
    for key in [
        "connectDomains",
        "resourceDomains",
        "frameDomains",
        "baseUriDomains",
    ] {
        let domains: Vec<&str> = value[key]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .filter(|domain| is_domain(domain))
            .take(MAX_DOMAINS)
            .collect();
        if !domains.is_empty() {
            csp.insert(key.into(), json!(domains));
        }
    }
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

/// `readMcpAppReference`: the app a tool's output names, bounded.
pub fn read_reference(value: &Value) -> Option<Value> {
    let bounded = |key: &str, max: usize| {
        value[key]
            .as_str()
            .filter(|text| text.encode_utf16().count() <= max)
    };
    let name = |key: &str| {
        bounded(key, MAX_NAME_LENGTH).filter(|text| !crate::mcp_oauth::js_trim(text).is_empty())
    };
    let mut reference = json!({
        "attachmentId": name("attachmentId")?,
        "server": name("server")?,
        "tool": name("tool")?,
        "resourceUri": bounded("resourceUri", 4096).filter(|uri| uri.starts_with("ui://"))?,
    });
    if let Some(csp) = read_csp(&value["csp"]) {
        reference["csp"] = csp;
    }
    if let Some(permissions) = read_permissions(&value["permissions"]) {
        reference["permissions"] = permissions;
    }
    if value["prefersBorder"].is_boolean() {
        reference["prefersBorder"] = value["prefersBorder"].clone();
    }
    Some(reference)
}

/// `mcpAppFromToolItem`, given the item's compacted output.
pub fn of_tool(tool_name: &str, output: &Value) -> Option<Value> {
    let app = output.get("t3McpApp")?;
    let (server, tool) = (app["server"].as_str()?, app["tool"].as_str()?);
    (tool_name == format!("{server}.{tool}") || tool_name == claude_tool_name(server, tool))
        .then(|| app.clone())
}

struct Refusal {
    reason: &'static str,
    cause: Option<Value>,
    /// The thread that could not be read, when it is not the app's own.
    thread_id: Option<String>,
}

impl Refusal {
    fn new(reason: &'static str) -> Self {
        Self {
            reason,
            cause: None,
            thread_id: None,
        }
    }

    fn failed(cause: Value) -> Self {
        Self {
            cause: Some(cause),
            ..Self::new("request-failed")
        }
    }

    fn unread(thread_id: &str, name: &str, message: &str) -> Self {
        let cause = json!({
            "name": "OrchestratorProjectionError",
            "message": format!("Failed to load orchestration projection for thread {thread_id}."),
            "cause": {"name": name, "message": message},
        });
        Self {
            thread_id: Some(thread_id.to_owned()),
            ..Self::failed(cause)
        }
    }

    fn into_error(self, thread_id: &str) -> Value {
        let mut error = json!({
            "_tag": "McpAppRequestError",
            "threadId": self.thread_id.as_deref().unwrap_or(thread_id),
            "reason": self.reason,
        });
        if let Some(cause) = self.cause {
            error["cause"] = cause;
        }
        error
    }
}

struct App {
    server: String,
    tool: String,
    provider_thread_id: String,
}

fn payload_of(
    connection: &Connection,
    sql: &str,
    parameters: impl rusqlite::Params,
) -> rusqlite::Result<Option<Value>> {
    connection
        .query_row(sql, parameters, |row| row.get::<_, String>(0))
        .optional()?
        .map(|payload| parse_payload(&payload))
        .transpose()
}

fn resolve_app(connection: &Connection, thread_id: &str, item_id: &str) -> Result<App, Refusal> {
    let item = payload_of(
        connection,
        "SELECT payload_json FROM orchestration_v2_projection_turn_items
         WHERE turn_item_id = ?1 AND thread_id = ?2",
        [item_id, thread_id],
    )
    .map_err(|error| Refusal::unread(thread_id, "ProjectionStoreReadError", &error.to_string()))?
    .filter(|item| item["type"] == "dynamic_tool")
    .ok_or(Refusal::new("not-an-app"))?;
    let name = str_field(&item, "toolName").unwrap_or_default();
    let app = super::wire::compact_dynamic_tool_output(item.get("output"), None)
        .and_then(|output| of_tool(name, &output));
    match (app, str_field(&item, "providerThreadId")) {
        (Some(app), Some(provider_thread_id)) => Ok(App {
            server: app["server"].as_str().unwrap_or_default().to_owned(),
            tool: app["tool"].as_str().unwrap_or_default().to_owned(),
            provider_thread_id: provider_thread_id.to_owned(),
        }),
        _ => Err(Refusal::new("not-an-app")),
    }
}

/// Whether `thread_id` is `ancestor` or was forked, at any depth, from it.
fn descends_from(
    connection: &Connection,
    thread_id: &str,
    ancestor: &str,
) -> Result<bool, Refusal> {
    let mut seen = Vec::new();
    let mut current = Some(thread_id.to_owned());
    while let Some(id) = current.filter(|id| !seen.contains(id)) {
        if id == ancestor {
            return Ok(true);
        }
        let thread = payload_of(
            connection,
            "SELECT payload_json FROM orchestration_v2_projection_threads WHERE thread_id = ?1",
            [&id],
        )
        .map_err(|error| Refusal::unread(&id, "ProjectionStoreReadError", &error.to_string()))?
        .ok_or_else(|| {
            Refusal::unread(
                &id,
                "ProjectionStoreThreadNotFoundError",
                &format!("No orchestration projection exists for thread {id}."),
            )
        })?;
        let lineage = &thread["lineage"];
        current = (lineage["relationshipToParent"] == "fork")
            .then(|| str_field(lineage, "parentThreadId").map(str::to_owned))
            .flatten();
        seen.push(id);
    }
    Ok(false)
}

fn context_text(input: &Value) -> Result<String, Refusal> {
    let mut texts = Vec::new();
    for block in input["content"].as_array().into_iter().flatten() {
        let text = block["text"]
            .as_str()
            .filter(|_| block["type"] == "text")
            .ok_or(Refusal::new("unsupported-content"))?;
        texts.push(text.to_owned());
    }
    if let Some(structured) = input.get("structuredContent") {
        texts.push(crate::host::usage::js_json(structured));
    }
    let text = texts.join("\n");
    if text.len() > MODEL_CONTEXT_MAX_BYTES {
        return Err(Refusal::failed(error_defect("Model context is too large.")));
    }
    Ok(text)
}

fn store_context(
    connection: &Connection,
    thread_id: &str,
    item_id: &str,
    app: &App,
    text: &str,
) -> rusqlite::Result<()> {
    if crate::mcp_oauth::js_trim(text).is_empty() {
        connection.execute(
            "DELETE FROM mcp_app_model_context WHERE thread_id = ?1 AND item_id = ?2",
            [thread_id, item_id],
        )?;
        return Ok(());
    }
    connection.execute(
        "INSERT INTO mcp_app_model_context (thread_id, item_id, server, tool, text, updated_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)
         ON CONFLICT(thread_id, item_id) DO UPDATE
         SET text = excluded.text, updated_at = excluded.updated_at",
        params![
            thread_id,
            item_id,
            app.server,
            app.tool,
            text,
            crate::time::now_iso()
        ],
    )?;
    Ok(())
}

fn decode(tag: &str, payload: &Value) -> Result<Value, String> {
    let id = trimmed(usize::MAX);
    let anything = |value: &Value| Ok(value.clone());
    let record = |value: &Value| {
        value
            .as_object()
            .map(|_| value.clone())
            .ok_or_else(|| "Expected object".to_owned())
    };
    let list = |value: &Value| array(value, usize::MAX, &anything);
    let mut fields: Vec<crate::schema::Field<'_>> =
        vec![("threadId", Required, &id), ("itemId", Required, &id)];
    match tag {
        "mcpApps.callTool" => {
            fields.push(("name", Required, &id));
            fields.push(("arguments", Required, &record));
        }
        "mcpApps.toolInfo" => fields.push(("name", Required, &id)),
        "mcpApps.readResource" => fields.push(("uri", Required, &id)),
        _ => {
            fields.push(("conversationThreadId", Required, &id));
            fields.push(("content", Optional, &list));
            fields.push(("structuredContent", Optional, &record));
        }
    }
    object(payload, "object", &fields)
}

pub async fn call(state: &SharedState, tag: &str, payload: &Value) -> Reply {
    let input = match decode(tag, payload) {
        Ok(input) => input,
        Err(message) => return die(message),
    };
    let thread_id = input["threadId"].as_str().unwrap_or_default().to_owned();
    let result = if tag == "mcpApps.updateModelContext" {
        update_model_context(state, input).await
    } else {
        reach_server(state, tag, &input).await
    };
    match result {
        Ok(value) => success(value),
        Err(refusal) => fail(refusal.into_error(&thread_id)),
    }
}

async fn update_model_context(state: &SharedState, input: Value) -> Result<Value, Refusal> {
    let stored = state
        .write(move |connection| {
            let (thread_id, item_id, conversation) = (
                input["threadId"].as_str().unwrap_or_default(),
                input["itemId"].as_str().unwrap_or_default(),
                input["conversationThreadId"].as_str().unwrap_or_default(),
            );
            let checked = resolve_app(connection, thread_id, item_id).and_then(|app| {
                if !descends_from(connection, conversation, thread_id)? {
                    return Err(Refusal::new("not-an-app"));
                }
                Ok((app, context_text(&input)?))
            });
            match checked {
                Ok((app, text)) => {
                    store_context(connection, conversation, item_id, &app, &text)?;
                    Ok(Ok(Value::Null))
                }
                Err(refusal) => Ok(Err(refusal)),
            }
        })
        .await;
    stored.unwrap_or_else(|error| {
        Err(Refusal::failed(tagged_defect(
            "McpAppModelContextError",
            "An error has occurred",
            Some(error_defect(error.to_string())),
        )))
    })
}

impl From<Failure> for Refusal {
    fn from(failure: Failure) -> Self {
        match failure {
            Failure::Stopped => Self::new("session-stopped"),
            Failure::Unsupported => Self::new("provider-unsupported"),
            Failure::SignIn(text) => Self::failed(error_defect(text)),
            Failure::Failed(cause) => Self::failed(cause),
        }
    }
}

/// `mcpAppToolCallableByApp`.
fn is_callable(tool: &Value) -> bool {
    tool["_meta"]["ui"]["visibility"]
        .as_array()
        .is_none_or(|seen_by| seen_by.iter().any(|one| one == "app"))
}

/// Asks the server behind an app. A stopped session is reported, never started: showing an app
/// must not spend a turn.
async fn reach_server(state: &SharedState, tag: &str, input: &Value) -> Result<Value, Refusal> {
    let thread_id = input["threadId"].as_str().unwrap_or_default().to_owned();
    let item_id = input["itemId"].as_str().unwrap_or_default().to_owned();
    let id = thread_id.clone();
    let (app, provider_thread) = state
        .read(move |connection| {
            let app = match resolve_app(connection, &id, &item_id) {
                Ok(app) => app,
                Err(refusal) => return Ok(Err(refusal)),
            };
            let provider_thread = payload_of(
                connection,
                "SELECT payload_json FROM orchestration_v2_projection_provider_threads
                 WHERE provider_thread_id = ?1 AND thread_id = ?2",
                [&app.provider_thread_id, &id],
            )?;
            Ok(Ok((app, provider_thread.unwrap_or_default())))
        })
        .await
        .map_err(|error| {
            Refusal::unread(&thread_id, "ProjectionStoreReadError", &error.to_string())
        })??;
    let providers = &state.orchestrator.providers;
    let live = providers.mcp_live(&provider_thread).await?;
    if tag == "mcpApps.readResource" {
        let uri = input["uri"].as_str().unwrap_or_default();
        return Ok(live.read_resource(providers, &app.server, uri).await?);
    }
    let name = input["name"].as_str().unwrap_or_default();
    let tools = live.list_tools(providers, &app.server).await?;
    let tool = tools.iter().find(|tool| tool["name"] == name);
    if tag == "mcpApps.toolInfo" {
        let annotations = |key: &str| tool.map(|tool| &tool["annotations"][key]);
        let mut info = json!({
            "callable": tool.is_some_and(is_callable),
            "readOnly": annotations("readOnlyHint").is_some_and(|hint| hint == true),
        });
        if let Some(title) = annotations("title").and_then(Value::as_str) {
            info["title"] = json!(title);
        }
        if let Some(tool) = tool {
            info["tool"] = tool.clone();
        }
        return Ok(info);
    }
    // The page's own checks cannot be trusted with a tool hidden from apps.
    if !tool.is_some_and(is_callable) {
        return Err(Refusal::new("tool-not-callable"));
    }
    Ok(live
        .call_tool(providers, &app.server, name, &input["arguments"])
        .await?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_policy_takes_plain_origins_only() {
        for good in [
            "https://a.example",
            "WSS://*.a-b.example:443",
            "http://localhost:3000",
        ] {
            assert!(is_domain(good), "{good}");
        }
        for bad in [
            "https://*",
            "https://a.example/path",
            "https://a.example;script-src *",
            "https://a.example:",
            "https://user@a.example",
            "data:",
            "'self'",
            "*",
        ] {
            assert!(!is_domain(bad), "{bad}");
        }
    }

    #[test]
    fn an_app_belongs_to_the_tool_call_that_names_it() {
        let output = |server: &str| json!({"t3McpApp": {"server": server, "tool": "show map"}});
        assert!(of_tool("maps.show map", &output("maps")).is_some());
        assert!(of_tool("mcp__maps__show_map", &output("maps")).is_some());
        assert!(
            of_tool(
                "mcp__claude_ai_My_Maps__show_map",
                &output("claude.ai (My  Maps)")
            )
            .is_some()
        );
        assert!(of_tool("mcp__other__show_map", &output("maps")).is_none());
        assert!(of_tool("Bash", &output("maps")).is_none());
    }
}
