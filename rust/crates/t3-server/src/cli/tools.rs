//! The running server's MCP tools, called the way an outside agent calls them
//! (`withThreadTools` in `cli/thread.ts`), and errors that print as one line.

use serde_json::{Value, json};

use crate::auth::{ClientMetadata, MCP_CLIENT_SUBJECT, NewSession, SessionMethod};
use crate::provider::mcp_bridge::McpHttp;

use super::Failure;
use super::home::{self, Home};
use super::parser::Args;
use super::running_server::live_runtime_state;

const PROTOCOL_VERSION: &str = "2025-06-18";
/// JSON-RPC's invalid params: the arguments failed the tool's schema, or no such tool is there.
const INVALID_PARAMS: i64 = -32602;

/// An outcome a script expects: one line on stderr.
pub fn line(message: impl Into<String>) -> Failure {
    Failure::Line {
        message: message.into(),
        code: 1,
    }
}

pub struct Tools {
    http: McpHttp,
    origin: String,
    next_id: std::cell::Cell<u32>,
}

enum RequestError {
    Unreachable(String),
    Refused { code: i64, message: String },
}

impl Tools {
    /// Sends one message and returns what came back, answering the server's own requests.
    async fn post(&self, message: Value) -> Result<Vec<Value>, RequestError> {
        let mut answers = Vec::new();
        let mut queue = vec![message];
        while let Some(message) = queue.pop() {
            let received = self.http.post(message.to_string(), |payload| {
                if payload.get("id").is_none() || !payload["method"].is_string() {
                    answers.push(payload);
                } else if payload["method"] == "ping" {
                    queue.push(json!({"jsonrpc": "2.0", "id": payload["id"], "result": {}}));
                } else {
                    queue.push(json!({"jsonrpc": "2.0", "id": payload["id"],
                        "error": {"code": -32601, "message": "Method not found"}}));
                }
            });
            received.await.map_err(|error| {
                // A refused status has words of its own; anything else is `fetch`'s one message.
                RequestError::Unreachable(if error.starts_with("T3 Code MCP") {
                    error
                } else {
                    "fetch failed".into()
                })
            })?;
        }
        Ok(answers)
    }

    async fn request(&self, method: &str, params: Value) -> Result<Value, RequestError> {
        let id = format!("t3-cli-{}", self.next_id.replace(self.next_id.get() + 1));
        let sent = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
        let answers = self.post(sent).await?;
        let mut answer = answers
            .into_iter()
            .find(|answer| answer["id"] == *id)
            .ok_or_else(|| RequestError::Unreachable(format!("T3 Code MCP {method} failed.")))?;
        match answer.get("error") {
            None => Ok(answer["result"].take()),
            Some(error) => Err(match (error["code"].as_i64(), error["message"].as_str()) {
                (Some(code), Some(message)) => RequestError::Refused {
                    code,
                    message: message.to_owned(),
                },
                _ => RequestError::Unreachable(format!("T3 Code MCP {method} failed: {error}")),
            }),
        }
    }

    fn unreachable(&self, reason: &str) -> Failure {
        line(format!(
            "Could not reach the T3 Code server at {}. {reason}",
            self.origin
        ))
    }

    async fn initialize(&self) -> Result<(), RequestError> {
        let client = json!({"name": "t3-thread-cli", "version": "0.0.0"});
        self.request(
            "initialize",
            json!({"protocolVersion": PROTOCOL_VERSION, "capabilities": {}, "clientInfo": client}),
        )
        .await?;
        self.post(json!({"jsonrpc": "2.0", "method": "notifications/initialized"}))
            .await?;
        Ok(())
    }

    /// Calls `tool` and returns its structured result, which holds each of `fields`.
    pub async fn call(
        &self,
        tool: &str,
        arguments: Value,
        fields: &[&str],
    ) -> Result<Value, Failure> {
        let mut result = self
            .request("tools/call", json!({"name": tool, "arguments": arguments}))
            .await
            .map_err(|error| match error {
                RequestError::Unreachable(reason) => self.unreachable(&reason),
                RequestError::Refused { code, message }
                    if code == INVALID_PARAMS && message == format!("Tool '{tool}' not found") =>
                {
                    line(format!(
                        "This T3 Code server has no {tool} tool. Update T3 Code, then retry."
                    ))
                }
                RequestError::Refused { code, message } => {
                    static BREAKS: std::sync::LazyLock<regex::Regex> =
                        std::sync::LazyLock::new(|| {
                            regex::Regex::new(r"\s*\n\s*").expect("line break pattern")
                        });
                    let what = if code == INVALID_PARAMS {
                        "arguments"
                    } else {
                        "request"
                    };
                    let message = BREAKS.replace_all(&message, " ");
                    line(format!("The server refused the {what}: {message}"))
                }
            })?;
        if result["isError"] == true {
            let text = result["content"]
                .as_array()
                .and_then(|parts| parts.iter().find_map(|part| part["text"].as_str()))
                .unwrap_or_default();
            let failure = serde_json::from_str::<Value>(text).ok();
            let detail = failure
                .as_ref()
                .filter(|failure| failure["code"].is_string())
                .and_then(|failure| failure["message"].as_str());
            return Err(line(match detail {
                Some(detail) => detail,
                None if text.is_empty() => "The tool call failed.",
                None => text,
            }));
        }
        let content = result["structuredContent"].take();
        if fields.iter().all(|field| content.get(field).is_some()) {
            return Ok(content);
        }
        Err(line(format!(
            "The server sent an unexpected {tool} result. Update the t3 CLI to match the server."
        )))
    }
}

/// `withThreadTools`: signs in as a short-lived MCP client of the running server, and ends that
/// session with the command.
pub async fn with_tools<T>(
    args: &Args,
    label: &str,
    run: impl AsyncFnOnce(&Tools) -> Result<T, Failure>,
) -> Result<T, Failure> {
    let home = Home::open(home::config(args, true)?)?;
    let Some(running) = live_runtime_state(&home.config.state_dir) else {
        return Err(line(format!(
            "No running T3 Code server uses {}. Start T3 Code, then retry.",
            home.config.base_dir.display()
        )));
    };
    // The command runs as the machine's owner; new threads still start in their project's mode.
    let access = "full-access";
    let scopes: Vec<String> = crate::mcp_oauth::mcp_client_scopes(access)
        .into_iter()
        .map(str::to_owned)
        .collect();
    let session = home.db.write(|connection| {
        home.auth.issue(
            connection,
            &NewSession {
                subject: MCP_CLIENT_SUBJECT,
                scopes: &scopes,
                method: SessionMethod::Bearer,
                client: &ClientMetadata {
                    label: Some(label.into()),
                    device_type: Some("bot".into()),
                    ..ClientMetadata::default()
                },
                runtime_mode_ceiling: Some(access),
                peer_link: false,
                proof_key: None,
                ttl_ms: None,
            },
        )
    })?;
    let origin = running["origin"].as_str().unwrap_or_default().to_owned();
    let authorization = format!("Bearer {}", session.token);
    let tools = Tools {
        http: McpHttp::new(&format!("{origin}/mcp"), &authorization, None),
        origin,
        next_id: std::cell::Cell::new(0),
    };
    let result = match tools.initialize().await {
        Ok(()) => run(&tools).await,
        Err(RequestError::Unreachable(reason)) => Err(tools.unreachable(&reason)),
        Err(RequestError::Refused { code, message }) => Err(tools.unreachable(&format!(
            "T3 Code MCP initialize failed: {}",
            json!({"code": code, "message": message})
        ))),
    };
    let _ = tools.http.terminate().await;
    // The session also ends by itself.
    let _ = home.db.write(|connection| {
        crate::host::access::revoke_client_session(connection, None, &session.session_id)
    });
    result
}
