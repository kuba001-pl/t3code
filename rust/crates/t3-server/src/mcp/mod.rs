//! `/mcp`: T3's MCP server (`apps/server/src/mcp/McpHttpServer.ts`), the part agents need to
//! reach toolkits: MCP over streamable HTTP with JSON responses (`initialize`, `ping`,
//! `tools/list`, `tools/call`), authenticated by an MCP-client session's bearer token. Add a
//! toolkit by appending it to [`TOOLKITS`].
//!
//! The TS server also takes per-provider-session tokens bound to a thread; this server launches
//! no agents yet, so a client session's calls run as the thread `mcp:<session id>`.

use axum::Router;
use axum::extract::State;
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use base64::Engine as _;
use futures_util::future::BoxFuture;
use serde_json::{Value, json};

pub mod token;

use crate::SharedState;
use crate::auth::{CredentialFailure, MCP_CLIENT_SUBJECT, Session, header as read_header};

pub const MCP_PATH: &str = "/mcp";
const PROTOCOL_VERSIONS: [&str; 4] = ["2025-11-25", "2025-06-18", "2025-03-26", "2024-11-05"];
const DEFAULT_PROTOCOL: &str = "2025-06-18";
/// Effect's `TOOL_ERROR_META_KEY`.
const TOOL_ERROR_META: &str = "website.effect/toolError";

/// Who is calling: the session and the thread its device sessions belong to.
pub struct Caller {
    pub session: Session,
    pub thread_id: String,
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

/// MCP-client sessions only; app sessions never reach `/mcp`, and `/mcp` is the only route MCP
/// sessions reach.
async fn authenticate(state: &SharedState, headers: &HeaderMap) -> Result<Session, Response> {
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
    let inner = state.clone();
    let session = state
        .read(move |connection| Ok(inner.auth.verify_session_token(connection, &token)))
        .await
        .unwrap_or(Err(CredentialFailure::Invalid));
    match session {
        Ok(session) if session.subject == MCP_CLIENT_SUBJECT => Ok(session),
        _ => Err(unauthorized(true)),
    }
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
    let session = match authenticate(&state, &headers).await {
        Ok(session) => session,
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
    let caller = Caller {
        thread_id: format!("mcp:{}", session.session_id),
        session,
    };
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
            let tools: Vec<Value> = TOOLKITS
                .iter()
                .flat_map(|toolkit| (toolkit.tools)())
                .map(|tool| {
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
                })
                .collect();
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
    let def = TOOLKITS
        .iter()
        .flat_map(|toolkit| (toolkit.tools)())
        .find(|tool| tool.name == name)?;
    let scope = if def.read_only {
        "orchestration:read"
    } else {
        "orchestration:operate"
    };
    let result = if caller.session.has_scope(scope) {
        let mut found = None;
        for toolkit in TOOLKITS {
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
