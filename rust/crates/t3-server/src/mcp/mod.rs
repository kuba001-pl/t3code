//! `/mcp`: T3's MCP server (`apps/server/src/mcp/McpHttpServer.ts`), the part agents need to
//! reach toolkits: MCP over streamable HTTP with JSON responses (`initialize`, `ping`,
//! `tools/list`, `tools/call`). Two credentials reach it: a launched agent's thread credential
//! ([`sessions`], bound to one thread and its capabilities), and an outside MCP client's session
//! (OAuth or `t3 mcp-token`), which acts on no thread. Peer links are refused. Add a toolkit by
//! appending it to [`TOOLKITS`].

use axum::Router;
use axum::extract::State;
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use base64::Engine as _;
use futures_util::future::BoxFuture;
use serde_json::{Value, json};

pub mod registry;
pub mod sessions;
pub mod token;

use crate::SharedState;
use crate::auth::{
    CredentialFailure, MCP_CLIENT_SUBJECT, Session, SessionMethod, header as read_header,
};
use registry::ThreadCredential;

pub const MCP_PATH: &str = "/mcp";
const PROTOCOL_VERSIONS: [&str; 4] = ["2025-11-25", "2025-06-18", "2025-03-26", "2024-11-05"];
const DEFAULT_PROTOCOL: &str = "2025-06-18";
/// Effect's `TOOL_ERROR_META_KEY`.
const TOOL_ERROR_META: &str = "website.effect/toolError";

/// Who is calling (`McpInvocationScope`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Caller {
    /// The thread a launched agent's credential is bound to; `None` for an outside client.
    pub thread_id: Option<String>,
    /// `McpCapability` names the thread credential carries; an outside client has none.
    pub capabilities: Vec<String>,
    scopes: Vec<String>,
}

impl Caller {
    fn thread(credential: ThreadCredential) -> Self {
        Self {
            thread_id: Some(credential.thread_id),
            capabilities: credential.capabilities,
            // A launched agent acts in its own thread.
            scopes: vec!["orchestration:read".into(), "orchestration:operate".into()],
        }
    }

    fn client(session: Session) -> Self {
        Self {
            thread_id: None,
            capabilities: Vec::new(),
            scopes: session.scopes,
        }
    }

    /// `requireThreadMcpCapability`: the thread, when the caller is one holding `capability`.
    pub fn thread_with(&self, capability: &str) -> Option<&str> {
        self.thread_id
            .as_deref()
            .filter(|_| self.capabilities.iter().any(|c| c == capability))
    }

    fn has_scope(&self, scope: &str) -> bool {
        self.scopes.iter().any(|held| held == scope)
    }
}

pub struct ToolDef {
    pub name: &'static str,
    pub title: &'static str,
    pub description: &'static str,
    pub input_schema: Value,
    pub read_only: bool,
    pub destructive: bool,
    pub idempotent: bool,
    pub open_world: bool,
}

pub enum ToolOutput {
    Json(Value),
    /// Metadata as text and structured content, the PNG as an image block.
    Image {
        metadata: Value,
        png: Vec<u8>,
    },
}

/// `Err` carries the tool's tagged failure.
pub type ToolResult = Result<ToolOutput, Value>;

pub struct Toolkit {
    pub tools: fn() -> Vec<ToolDef>,
    /// `McpSchema.EnabledWhen`: whether this caller sees (and may call) the toolkit's tools.
    pub enabled: fn(&Caller) -> bool,
    /// `None` when the toolkit has no tool of that name.
    pub call: for<'a> fn(
        &'a SharedState,
        &'a Caller,
        &'a str,
        Value,
    ) -> BoxFuture<'a, Option<ToolResult>>,
}

const TOOLKITS: &[Toolkit] = &[crate::device::tools::TOOLKIT];

pub fn routes() -> Router<SharedState> {
    Router::new().route(MCP_PATH, post(handle).get(no_stream).delete(end_session))
}

/// No server-initiated stream is offered.
async fn no_stream() -> Response {
    StatusCode::METHOD_NOT_ALLOWED.into_response()
}

async fn end_session() -> Response {
    StatusCode::ACCEPTED.into_response()
}

fn unauthorized(presented: bool) -> Response {
    let challenge = if presented {
        "Bearer error=\"invalid_token\""
    } else {
        "Bearer"
    };
    (
        StatusCode::UNAUTHORIZED,
        [
            (header::CACHE_CONTROL, "no-store"),
            (header::WWW_AUTHENTICATE, challenge),
        ],
        axum::Json(json!({
            "error": "invalid_mcp_credential",
            "message": "A valid T3 Code MCP credential is required.",
        })),
    )
        .into_response()
}

/// A thread credential, or an MCP-client bearer session (`authenticateMcpClient`); app sessions
/// never reach `/mcp`, and `/mcp` is the only route MCP sessions reach. Peer links are refused.
async fn authenticate(state: &SharedState, headers: &HeaderMap) -> Result<Caller, Response> {
    let token = read_header(headers, "authorization")
        .and_then(|value| {
            let (scheme, token) = value.trim().split_once(' ')?;
            scheme
                .eq_ignore_ascii_case("bearer")
                .then(|| token.trim().to_owned())
        })
        .filter(|token| !token.is_empty());
    let Some(token) = token else {
        return Err(unauthorized(false));
    };
    if let Some(credential) = state.auth.thread_credentials.resolve(&token) {
        return Ok(Caller::thread(credential));
    }
    if registry::looks_like_token(&token) {
        let inner = state.clone();
        let staged = token.clone();
        if let Ok(Some(credential)) = state
            .write(move |connection| inner.auth.thread_credentials.adopt(connection, &staged))
            .await
        {
            return Ok(Caller::thread(credential));
        }
        return Err(unauthorized(true));
    }
    if state.auth.is_peer_link_token(&token) {
        return Err(unauthorized(true));
    }
    let inner = state.clone();
    let session = state
        .read(move |connection| Ok(inner.auth.verify_session_token(connection, &token)))
        .await
        .unwrap_or(Err(CredentialFailure::Invalid));
    match session {
        Ok(session)
            if session.subject == MCP_CLIENT_SUBJECT
                && session.method == SessionMethod::Bearer.as_str() =>
        {
            Ok(Caller::client(session))
        }
        _ => Err(unauthorized(true)),
    }
}

/// A tool as `tools/list` advertises it, keys in the TS server's order (`McpHttpServer.ts`).
pub(crate) fn listing(tool: &ToolDef) -> Value {
    json!({
        "name": tool.name,
        "description": tool.description,
        "inputSchema": tool.input_schema,
        "annotations": {
            "title": tool.title,
            "readOnlyHint": tool.read_only,
            "destructiveHint": tool.destructive,
            "idempotentHint": tool.idempotent,
            "openWorldHint": tool.open_world,
        },
    })
}

/// The tools `caller` sees.
fn tools_for(caller: &Caller) -> impl Iterator<Item = ToolDef> + '_ {
    TOOLKITS
        .iter()
        .filter(|toolkit| (toolkit.enabled)(caller))
        .flat_map(|toolkit| (toolkit.tools)())
}

fn rpc_result(id: &Value, result: Value) -> Response {
    axum::Json(json!({"jsonrpc": "2.0", "id": id, "result": result})).into_response()
}

fn rpc_error(id: &Value, code: i64, message: impl Into<String>) -> Response {
    axum::Json(json!({
        "jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message.into()},
    }))
    .into_response()
}

async fn handle(State(state): State<SharedState>, headers: HeaderMap, body: String) -> Response {
    // The transport admits no browser origin; refuse it before credentials, as the spec asks.
    if headers.contains_key(header::ORIGIN) {
        return StatusCode::FORBIDDEN.into_response();
    }
    let caller = match authenticate(&state, &headers).await {
        Ok(caller) => caller,
        Err(response) => return response,
    };
    let Ok(message) = serde_json::from_str::<Value>(&body) else {
        return rpc_error(&Value::Null, -32700, "Parse error");
    };
    let Some(method) = message.get("method").and_then(Value::as_str) else {
        return rpc_error(&Value::Null, -32600, "Invalid Request");
    };
    let Some(id) = message.get("id").cloned() else {
        // A notification (`notifications/initialized`, cancellations): nothing to answer.
        return StatusCode::ACCEPTED.into_response();
    };
    let params = message.get("params").cloned().unwrap_or(Value::Null);
    match method {
        "initialize" => {
            let asked = params.get("protocolVersion").and_then(Value::as_str);
            let version = asked
                .filter(|v| PROTOCOL_VERSIONS.contains(v))
                .unwrap_or(DEFAULT_PROTOCOL);
            let mut response = rpc_result(
                &id,
                json!({
                    "protocolVersion": version,
                    "capabilities": {"tools": {"listChanged": false}},
                    "serverInfo": {"name": "T3 Code", "version": crate::VERSION},
                }),
            );
            if let Ok(value) = HeaderValue::from_str(&uuid::Uuid::new_v4().to_string()) {
                response.headers_mut().insert("mcp-session-id", value);
            }
            response
        }
        "ping" => rpc_result(&id, json!({})),
        "tools/list" => {
            let tools: Vec<Value> = tools_for(&caller).map(|tool| listing(&tool)).collect();
            rpc_result(&id, json!({"tools": tools}))
        }
        "tools/call" => {
            let Some(name) = params.get("name").and_then(Value::as_str) else {
                return rpc_error(&id, -32602, "tools/call needs a tool name");
            };
            let args = params
                .get("arguments")
                .cloned()
                .unwrap_or_else(|| json!({}));
            match call_tool(&state, &caller, name, args).await {
                Some(result) => rpc_result(&id, result),
                None => rpc_error(&id, -32602, format!("Unknown tool: {name}")),
            }
        }
        _ => rpc_error(&id, -32601, format!("Method not found: {method}")),
    }
}

/// Runs a tool and shapes its `CallToolResult` the way Effect's `McpServer` does.
async fn call_tool(state: &SharedState, caller: &Caller, name: &str, args: Value) -> Option<Value> {
    let def = tools_for(caller).find(|tool| tool.name == name)?;
    let scope = if def.read_only {
        "orchestration:read"
    } else {
        "orchestration:operate"
    };
    let result = if caller.has_scope(scope) {
        let mut found = None;
        for toolkit in TOOLKITS.iter().filter(|toolkit| (toolkit.enabled)(caller)) {
            if let Some(result) = (toolkit.call)(state, caller, name, args.clone()).await {
                found = Some(result);
                break;
            }
        }
        found?
    } else {
        Err(json!({
            "_tag": "EnvironmentAuthorizationError",
            "message": format!("The MCP credential is missing required scope: {scope}."),
        }))
    };
    Some(match result {
        Ok(ToolOutput::Json(value)) => json!({
            "isError": false,
            "structuredContent": value,
            "content": [{"type": "text", "text": value.to_string()}],
        }),
        Ok(ToolOutput::Image { metadata, png }) => json!({
            "isError": false,
            "structuredContent": metadata,
            "content": [
                {"type": "text", "text": metadata.to_string()},
                {
                    "type": "image",
                    "mimeType": "image/png",
                    "data": base64::engine::general_purpose::STANDARD.encode(png),
                },
            ],
        }),
        Err(failure) => {
            let mut info = json!({"kind": "failure"});
            if let Some(tag) = failure.get("_tag").and_then(Value::as_str) {
                info["tag"] = json!(tag);
            }
            json!({
                "isError": true,
                "content": [{"type": "text", "text": failure.to_string()}],
                "_meta": {TOOL_ERROR_META: info},
            })
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(caller: &Caller) -> Vec<&'static str> {
        tools_for(caller).map(|tool| tool.name).collect()
    }

    fn thread_caller(capabilities: &[&str]) -> Caller {
        Caller::thread(ThreadCredential {
            provider_session_id: "ps".into(),
            thread_id: "thread-1".into(),
            provider_instance_id: "codex".into(),
            capabilities: capabilities.iter().map(|c| (*c).to_owned()).collect(),
            subagent: false,
            issued_at_ms: 0,
        })
    }

    #[test]
    fn outside_clients_never_see_thread_tools() {
        let client = Caller::client(Session {
            session_id: "s".into(),
            subject: MCP_CLIENT_SUBJECT.into(),
            scopes: vec!["orchestration:read".into(), "orchestration:operate".into()],
            method: SessionMethod::Bearer.as_str().into(),
            expires_at_ms: i64::MAX,
            settings_client: Default::default(),
            rpc_client_id: 0,
        });
        assert!(names(&client).is_empty());
        assert_eq!(client.thread_with("device"), None);
    }

    #[test]
    fn thread_credentials_see_device_tools_and_need_the_capability() {
        let agent = thread_caller(&["orchestration", "device"]);
        assert_eq!(
            names(&agent),
            [
                "device_list",
                "device_open",
                "device_screenshot",
                "device_close"
            ]
        );
        assert_eq!(agent.thread_with("device"), Some("thread-1"));
        // Listed like the TS tools, which only hide from outside clients; calls then say why.
        let without = thread_caller(&["orchestration"]);
        assert_eq!(names(&without).len(), 4);
        assert_eq!(without.thread_with("device"), None);
    }
}
