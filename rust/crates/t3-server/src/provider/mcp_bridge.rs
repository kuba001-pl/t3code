//! Reaching T3's HTTP `/mcp` for agents that cannot (`apps/server/src/mcp/AcpMcpStdioBridge.ts`
//! and `packages/provider-acp/src/server/mcpOverAcpBridge.ts`): the `t3 acp-mcp-bridge` stdio
//! server ACP agents launch, the `t3 acp-mcp-call` terminal fallback, and MCP over ACP
//! (`mcp/connect`, `mcp/message`, `mcp/disconnect`) for agents that advertise it.

use std::collections::HashMap;
use std::future::Future;
use std::sync::Arc;

use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt};
use tokio::sync::{Mutex, mpsc};

use super::acp_flavor::MCP_TOOL_EXPOSURE_HEADER;

/// `MCP_PROTOCOL_VERSION` of the terminal fallback's own session.
const MCP_PROTOCOL_VERSION: &str = "2025-06-18";
const MAX_CONNECTIONS: usize = 16;
const MAX_MESSAGE_BYTES: usize = 8 * 1024 * 1024;

/// One MCP session over T3's streamable HTTP endpoint.
pub struct McpHttp {
    client: reqwest::Client,
    endpoint: String,
    authorization: String,
    exposure: Option<String>,
    session_id: std::sync::Mutex<Option<String>>,
    protocol_version: std::sync::Mutex<Option<String>>,
}

/// The JSON-RPC payloads in a response body: one JSON value (or batch), or SSE `message` events.
struct Payloads {
    sse: bool,
    buffer: String,
}

impl Payloads {
    fn push(&mut self, text: &str, out: &mut Vec<Value>) {
        self.buffer.push_str(text);
        if !self.sse {
            return;
        }
        loop {
            let Some((index, length)) = separator(&self.buffer) else {
                return;
            };
            let event: String = self.buffer.drain(..index + length).collect();
            if let Some(value) = sse_data(&event[..index]) {
                out.push(value);
            }
        }
    }

    fn finish(mut self, out: &mut Vec<Value>) {
        if self.sse {
            let rest = std::mem::take(&mut self.buffer);
            if let Some(value) = sse_data(&rest) {
                out.push(value);
            }
        } else if let Ok(value) = serde_json::from_str::<Value>(&self.buffer) {
            match value {
                Value::Array(batch) => out.extend(batch),
                value => out.push(value),
            }
        }
    }
}

fn separator(text: &str) -> Option<(usize, usize)> {
    ["\r\n\r\n", "\n\n", "\r\r"]
        .iter()
        .filter_map(|sep| text.find(sep).map(|index| (index, sep.len())))
        .min_by_key(|(index, _)| *index)
}

/// `sseEventData`: the data of a default `message` event.
fn sse_data(event: &str) -> Option<Value> {
    let lines: Vec<&str> = event.split(['\n', '\r']).collect();
    if let Some(kind) = lines
        .iter()
        .rev()
        .find(|line| **line == "event" || line.starts_with("event:"))
    {
        let name = kind
            .trim_start_matches("event")
            .trim_start_matches(':')
            .trim();
        if !name.is_empty() && name != "message" {
            return None;
        }
    }
    let data: Vec<&str> = lines
        .iter()
        .filter_map(|line| line.strip_prefix("data:"))
        .map(str::trim_start)
        .collect();
    if data.is_empty() {
        return None;
    }
    serde_json::from_str(&data.join("\n")).ok()
}

fn protocol_version_of(payload: &Value) -> Option<String> {
    payload["result"]["protocolVersion"]
        .as_str()
        .filter(|version| !version.is_empty())
        .map(str::to_owned)
}

impl McpHttp {
    pub fn new(endpoint: &str, authorization: &str, exposure: Option<&str>) -> Self {
        Self {
            client: crate::http_client::builder().build().unwrap_or_default(),
            endpoint: endpoint.to_owned(),
            authorization: authorization.to_owned(),
            exposure: exposure.map(str::to_owned),
            session_id: std::sync::Mutex::new(None),
            protocol_version: std::sync::Mutex::new(None),
        }
    }

    fn headers(&self, request: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
        let mut request = request.header("authorization", &self.authorization);
        if let Some(exposure) = &self.exposure {
            request = request.header(MCP_TOOL_EXPOSURE_HEADER, exposure);
        }
        if let Some(session) = super::lock(&self.session_id).clone() {
            request = request.header("mcp-session-id", session);
        }
        if let Some(version) = super::lock(&self.protocol_version).clone() {
            request = request.header("mcp-protocol-version", version);
        }
        request
    }

    /// POSTs one message; `on_payload` sees each JSON-RPC payload of the answer as it arrives.
    pub async fn post(
        &self,
        body: String,
        mut on_payload: impl FnMut(Value),
    ) -> Result<(), String> {
        let request = self.headers(
            self.client
                .post(&self.endpoint)
                .header("content-type", "application/json")
                .header("accept", "application/json, text/event-stream"),
        );
        let mut response = request.body(body).send().await.map_err(|e| e.to_string())?;
        if let Some(session) = response
            .headers()
            .get("mcp-session-id")
            .and_then(|value| value.to_str().ok())
        {
            *super::lock(&self.session_id) = Some(session.to_owned());
        }
        let status = response.status();
        if !status.is_success() {
            return Err(format!(
                "T3 Code MCP endpoint responded with HTTP {}.",
                status.as_u16()
            ));
        }
        if status.as_u16() == 202 || status.as_u16() == 204 {
            return Ok(());
        }
        let sse = response
            .headers()
            .get("content-type")
            .and_then(|value| value.to_str().ok())
            .is_some_and(|value| value.contains("text/event-stream"));
        let mut payloads = Payloads {
            sse,
            buffer: String::new(),
        };
        let mut pending = Vec::new();
        let mut undecoded: Vec<u8> = Vec::new();
        while let Some(chunk) = response.chunk().await.map_err(|e| e.to_string())? {
            undecoded.extend_from_slice(&chunk);
            let valid = match std::str::from_utf8(&undecoded) {
                Ok(text) => text.len(),
                Err(error) => error.valid_up_to(),
            };
            let text: String = String::from_utf8_lossy(&undecoded[..valid]).into_owned();
            undecoded.drain(..valid);
            payloads.push(&text, &mut pending);
            for payload in pending.drain(..) {
                self.note(&payload);
                on_payload(payload);
            }
        }
        payloads.finish(&mut pending);
        for payload in pending {
            self.note(&payload);
            on_payload(payload);
        }
        Ok(())
    }

    fn note(&self, payload: &Value) {
        if let Some(version) = protocol_version_of(payload) {
            *super::lock(&self.protocol_version) = Some(version);
        }
    }

    /// Ends the MCP session, when the server issued one.
    pub async fn terminate(&self) -> Result<(), String> {
        if super::lock(&self.session_id).is_none() {
            return Ok(());
        }
        let request = self.headers(self.client.delete(&self.endpoint));
        let response = request.send().await.map_err(|e| e.to_string())?;
        if !response.status().is_success() && response.status().as_u16() != 404 {
            return Err(format!(
                "T3 Code MCP endpoint rejected disconnect with HTTP {}.",
                response.status().as_u16()
            ));
        }
        Ok(())
    }
}

fn env_endpoint(command: &str) -> Result<(String, String), String> {
    match (
        std::env::var("T3_ACP_MCP_ENDPOINT"),
        std::env::var("T3_ACP_MCP_AUTHORIZATION"),
    ) {
        (Ok(endpoint), Ok(authorization)) => Ok((endpoint, authorization)),
        _ => Err(format!(
            "{command} requires T3_ACP_MCP_ENDPOINT and T3_ACP_MCP_AUTHORIZATION."
        )),
    }
}

/// `t3 acp-mcp-bridge`: an MCP stdio server that forwards every line to T3's HTTP endpoint and
/// writes back what it answers. The handshake is serialized; other messages run concurrently.
pub async fn run_stdio_bridge() -> Result<(), String> {
    let (endpoint, authorization) = env_endpoint("acp-mcp-bridge")?;
    let exposure = std::env::var("T3_ACP_MCP_TOOL_EXPOSURE")
        .ok()
        .map(|value| value.trim().to_owned())
        .filter(|value| value == "deferred" || value == "deferred-proxy");
    let http = Arc::new(McpHttp::new(&endpoint, &authorization, exposure.as_deref()));
    let (out_tx, mut out_rx) = mpsc::unbounded_channel::<Value>();
    let writer = tokio::spawn(async move {
        let mut stdout = tokio::io::stdout();
        while let Some(message) = out_rx.recv().await {
            let mut line = message.to_string();
            line.push('\n');
            if stdout.write_all(line.as_bytes()).await.is_err() {
                break;
            }
            let _ = stdout.flush().await;
        }
    });
    let handshake = Arc::new(Mutex::new(()));
    let mut tasks = Vec::new();
    let mut lines = tokio::io::BufReader::new(tokio::io::stdin()).lines();
    while let Ok(Some(line)) = lines.next_line().await {
        if line.trim().is_empty() {
            continue;
        }
        let Ok(envelope) = serde_json::from_str::<Value>(&line) else {
            let _ = out_tx.send(json!({"jsonrpc": "2.0", "id": null,
                "error": {"code": -32700, "message": "Parse error"}}));
            continue;
        };
        if !envelope.is_object() {
            continue;
        }
        let method = envelope["method"].as_str().unwrap_or_default();
        let is_handshake = method == "initialize" || method == "notifications/initialized";
        let http = http.clone();
        let out = out_tx.clone();
        let handshake = handshake.clone();
        // A handshake message holds the lock while it is forwarded; others only wait for it.
        let guard = if is_handshake {
            Some(handshake.clone().lock_owned().await)
        } else {
            None
        };
        tasks.push(tokio::spawn(async move {
            if guard.is_none() {
                drop(handshake.lock().await);
            }
            let id = envelope.get("id").cloned();
            let result = http
                .post(line, |payload| match payload {
                    Value::Array(batch) => batch.into_iter().for_each(|entry| {
                        let _ = out.send(entry);
                    }),
                    payload => {
                        let _ = out.send(payload);
                    }
                })
                .await;
            drop(guard);
            if let (Err(error), Some(id)) = (result, id) {
                let message = if error.starts_with("T3 Code MCP endpoint") {
                    error
                } else {
                    format!("T3 Code MCP bridge request failed: {error}")
                };
                let _ = out.send(json!({"jsonrpc": "2.0", "id": id,
                    "error": {"code": -32603, "message": message}}));
            }
        }));
    }
    for task in tasks {
        let _ = task.await;
    }
    drop(out_tx);
    let _ = writer.await;
    Ok(())
}

/// One tool call in an MCP session of its own; `client` is its name and its request id prefix.
pub(crate) async fn call_tool(
    endpoint: &str,
    authorization: &str,
    client: (&str, &str),
    tool: &str,
    arguments: &Value,
) -> Result<Value, String> {
    let http = McpHttp::new(endpoint, authorization, None);
    let result = async {
        request(
            &http,
            &format!("{}-0", client.1),
            "initialize",
            json!({"protocolVersion": MCP_PROTOCOL_VERSION, "capabilities": {},
                "clientInfo": {"name": client.0, "version": "0.0.0"}}),
        )
        .await?;
        send(
            &http,
            json!({"jsonrpc": "2.0", "method": "notifications/initialized"}),
        )
        .await?;
        request(
            &http,
            &format!("{}-1", client.1),
            "tools/call",
            json!({"name": tool, "arguments": arguments}),
        )
        .await
    }
    .await;
    let _ = http.terminate().await;
    Ok(result?["result"].take())
}

/// `t3 acp-mcp-call <tool> <arguments-json|->`: one tool call over a fresh MCP session, its
/// `CallToolResult` printed as JSON.
pub async fn run_call(args: &[String]) -> Result<Value, String> {
    let (endpoint, authorization) = env_endpoint("acp-mcp-call")?;
    let (Some(tool), Some(arguments)) = (args.first(), args.get(1)) else {
        return Err(
            "acp-mcp-call requires <tool> and <arguments-json>, or - to read it from stdin."
                .to_owned(),
        );
    };
    let text = if arguments == "-" {
        let mut text = String::new();
        tokio::io::AsyncReadExt::read_to_string(&mut tokio::io::stdin(), &mut text)
            .await
            .map_err(|e| e.to_string())?;
        text
    } else {
        arguments.clone()
    };
    let parsed: Value = serde_json::from_str(&text)
        .map_err(|_| "acp-mcp-call arguments must be valid JSON.".to_owned())?;
    if !parsed.is_object() {
        return Err("acp-mcp-call arguments must be a JSON object.".to_owned());
    }
    let mut result = call_tool(
        &endpoint,
        &authorization,
        ("t3-code-acp-cli", "t3-cli"),
        tool,
        &parsed,
    )
    .await?;
    // Terminal callers see both fields, unlike native MCP clients that choose one.
    if let Some(structured) = result.get("structuredContent").filter(|v| !v.is_null()) {
        let encoded = structured.to_string();
        if let Some(content) = result["content"].as_array() {
            let kept: Vec<Value> = content
                .iter()
                .filter(|part| !(part["type"] == "text" && part["text"] == encoded.as_str()))
                .cloned()
                .collect();
            result["content"] = Value::Array(kept);
        }
    }
    Ok(result)
}

/// Sends a message, answering requests the server makes inside its response
/// (`replyToServerRequest`); returns the other payloads.
fn send(
    http: &McpHttp,
    message: Value,
) -> std::pin::Pin<Box<dyn Future<Output = Result<Vec<Value>, String>> + Send + '_>> {
    Box::pin(async move {
        let mut payloads = Vec::new();
        let mut server_requests = Vec::new();
        http.post(message.to_string(), |payload| {
            if payload.get("id").is_some() && payload["method"].is_string() {
                server_requests.push(payload);
            } else {
                payloads.push(payload);
            }
        })
        .await?;
        for request in server_requests {
            let reply = if request["method"] == "ping" {
                json!({"jsonrpc": "2.0", "id": request["id"], "result": {}})
            } else {
                json!({"jsonrpc": "2.0", "id": request["id"],
                    "error": {"code": -32601, "message": "Method not found"}})
            };
            send(http, reply).await?;
        }
        Ok(payloads)
    })
}

async fn request(http: &McpHttp, id: &str, method: &str, params: Value) -> Result<Value, String> {
    let payloads = send(
        http,
        json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}),
    )
    .await?;
    let envelope = payloads.into_iter().find(|payload| payload["id"] == id);
    match envelope {
        Some(envelope) if envelope.get("error").is_none() => Ok(envelope),
        Some(envelope) => Err(format!(
            "T3 Code MCP {method} failed: {}",
            envelope["error"]
        )),
        None => Err(format!("T3 Code MCP {method} failed.")),
    }
}

struct Connection {
    http: McpHttp,
    next_id: std::sync::atomic::AtomicI64,
    /// Held until the connection's `initialize` answer names a protocol version.
    negotiation: Mutex<()>,
}

/// MCP over ACP (`makeAcpMcpOverAcpBridge`): connections the agent opens to T3's `t3-code`
/// server, each its own MCP session over HTTP.
pub struct McpOverAcp {
    endpoint: String,
    authorization: String,
    exposure: Option<String>,
    connections: std::sync::Mutex<HashMap<String, Arc<Connection>>>,
}

impl McpOverAcp {
    pub fn new(endpoint: &str, authorization: &str, exposure: Option<&str>) -> Self {
        Self {
            endpoint: endpoint.to_owned(),
            authorization: authorization.to_owned(),
            exposure: exposure.map(str::to_owned),
            connections: std::sync::Mutex::new(HashMap::new()),
        }
    }

    fn connection(&self, params: &Value) -> Result<Arc<Connection>, String> {
        let id = params["connectionId"].as_str().unwrap_or_default();
        super::lock(&self.connections)
            .get(id)
            .cloned()
            .ok_or_else(|| format!("Unknown MCP-over-ACP connection \"{id}\"."))
    }

    async fn post(&self, connection: &Connection, message: Value) -> Result<Vec<Value>, String> {
        let body = message.to_string();
        if body.len() > MAX_MESSAGE_BYTES {
            return Err("MCP-over-ACP message exceeds 8 MiB.".to_owned());
        }
        let negotiated = super::lock(&connection.http.protocol_version).is_some();
        let _guard = if negotiated {
            None
        } else {
            Some(connection.negotiation.lock().await)
        };
        let mut payloads = Vec::new();
        connection
            .http
            .post(body, |payload| payloads.push(payload))
            .await?;
        Ok(payloads)
    }

    /// Answers an agent's `mcp/*` request; `None` for methods this bridge does not serve.
    pub async fn handle(&self, method: &str, params: &Value) -> Option<Result<Value, String>> {
        Some(match method {
            "mcp/connect" => self.connect(params),
            "mcp/message" => self.message(params).await,
            "mcp/disconnect" => self.disconnect(params).await,
            _ => return None,
        })
    }

    fn connect(&self, params: &Value) -> Result<Value, String> {
        let server = params["serverId"].as_str().unwrap_or_default();
        if server != "t3-code" {
            return Err(format!("Unknown ACP MCP server \"{server}\"."));
        }
        let mut connections = super::lock(&self.connections);
        if connections.len() >= MAX_CONNECTIONS {
            return Err("Too many MCP-over-ACP connections.".to_owned());
        }
        let id = uuid::Uuid::new_v4().to_string();
        connections.insert(
            id.clone(),
            Arc::new(Connection {
                http: McpHttp::new(
                    &self.endpoint,
                    &self.authorization,
                    self.exposure.as_deref(),
                ),
                next_id: std::sync::atomic::AtomicI64::new(0),
                negotiation: Mutex::new(()),
            }),
        );
        Ok(json!({"connectionId": id}))
    }

    async fn message(&self, params: &Value) -> Result<Value, String> {
        let connection = self.connection(params)?;
        let id = connection
            .next_id
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
            + 1;
        let mut message = json!({"jsonrpc": "2.0", "id": id, "method": params["method"]});
        if !params["params"].is_null() {
            message["params"] = params["params"].clone();
        }
        let payloads = self.post(&connection, message).await?;
        let envelope = payloads
            .into_iter()
            .find(|payload| payload["id"] == id)
            .ok_or_else(|| "MCP server did not return a matching response.".to_owned())?;
        if let Some(error) = envelope.get("error") {
            return Err(error["message"]
                .as_str()
                .filter(|m| !m.is_empty())
                .unwrap_or("The MCP server returned an error.")
                .to_owned());
        }
        Ok(envelope.get("result").cloned().unwrap_or(Value::Null))
    }

    /// An `mcp/message` notification from the agent.
    pub async fn notify(&self, params: &Value) {
        let Ok(connection) = self.connection(params) else {
            return;
        };
        let mut message = json!({"jsonrpc": "2.0", "method": params["method"]});
        if !params["params"].is_null() {
            message["params"] = params["params"].clone();
        }
        let _ = self.post(&connection, message).await;
    }

    async fn disconnect(&self, params: &Value) -> Result<Value, String> {
        let id = params["connectionId"]
            .as_str()
            .unwrap_or_default()
            .to_owned();
        let connection = self.connection(params)?;
        super::lock(&self.connections).remove(&id);
        let closed = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            connection.http.terminate(),
        )
        .await
        .unwrap_or_else(|_| Err("T3 Code MCP endpoint did not answer disconnect.".to_owned()));
        if let Err(error) = closed {
            super::lock(&self.connections).insert(id, connection);
            return Err(error);
        }
        Ok(json!({}))
    }

    /// Closes every connection (runtime teardown).
    pub async fn dispose(&self) {
        let ids: Vec<String> = super::lock(&self.connections).keys().cloned().collect();
        for id in ids {
            let _ = self.disconnect(&json!({"connectionId": id})).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sse_bodies_yield_message_events() {
        let mut payloads = Payloads {
            sse: true,
            buffer: String::new(),
        };
        let mut out = Vec::new();
        payloads.push(
            "event: message\ndata: {\"id\":1}\n\nevent: ping\ndata: {\"id\"",
            &mut out,
        );
        payloads.push(":2}\n\ndata: {\"id\":3}", &mut out);
        payloads.finish(&mut out);
        assert_eq!(out, vec![json!({"id": 1}), json!({"id": 3})]);
    }
}
