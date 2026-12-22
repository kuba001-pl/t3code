//! `PeerMcpClient`: calls a linked environment's T3 MCP tools as this environment's outside
//! agent. Each call carries the calling agent's limits, so the peer enforces the narrower of
//! those and the link's own access.

use std::collections::HashMap;
use std::sync::{LazyLock, Mutex, PoisonError};

use serde_json::{Value, json};

use super::{LinkError, Resolved};
use crate::SharedState;
use crate::auth::encode_uri_component;
use crate::mcp::tools::access::Limits;
use crate::mcp::tools::failure;
use crate::mcp::{
    LINK_EXPIRES_AT_HEADER, LINK_LABEL_HEADER, MODE_LIMIT_HEADER, SENDER_THREAD_HEADER,
};

/// The only MCP protocol version a T3 Code `/mcp` registers.
const PROTOCOL_VERSION: &str = "2025-06-18";
/// A title can be any length; the header carrying it stays well under HTTP header limits.
const SENDER_TITLE_MAX_LENGTH: usize = 200;

const NOTHING_SENT: &str = "The call did not run there. Retry once in a moment; if it fails again, tell the user instead of retrying.";
const OUTCOME_UNKNOWN: &str = "The call may still have run there. Retry a read once. Do not repeat a send or launch unless reading there shows it did not arrive; if you cannot tell, tell the user the outcome is unknown.";
const NO_LONGER_ACCEPTED: &str = "The linked environment no longer accepts this link. It may have been revoked there; link it again.";

/// The failure codes a peer's refusal keeps (`OrchestratorMcpFailure`).
const FAILURE_CODES: [&str; 16] = [
    "capability_denied",
    "parent_not_active",
    "provider_unavailable",
    "model_unavailable",
    "runtime_mode_escalation_denied",
    "interaction_mode_escalation_denied",
    "task_not_found",
    "task_not_cancellable",
    "thread_not_found",
    "run_not_found",
    "thread_not_sendable",
    "thread_not_interruptible",
    "invalid_request",
    "orchestration_error",
    "thread_credential_required",
    "target_required",
];

/// The thread here a call is made for.
pub struct Sender {
    pub environment_id: String,
    pub thread_id: String,
    pub title: String,
}

pub struct Call<'a> {
    pub environment_id: &'a str,
    pub tool: &'a str,
    pub arguments: Value,
    pub limits: Limits,
    pub sender: Option<Sender>,
}

/// What stopped a call before the peer's tool answered.
enum Broken {
    Link(LinkError),
    /// The handshake's own transport failure, kept apart from one after the tool request left.
    NotStarted,
    /// A 5xx from the peer's address, which says nothing lasting about the link.
    Gateway {
        status: u16,
        sent: bool,
    },
    ReplyLost,
    Refused(Value),
}

impl Broken {
    fn refused(code: &str, message: &str) -> Self {
        Self::Refused(failure(code, message))
    }

    /// The error a listing of the links shows; none for a peer that may only be asleep, which a
    /// listing checks again itself.
    fn recorded(&self) -> Option<String> {
        match self {
            Self::Link(error) if error.reason != "unreachable" => Some(error.message.clone()),
            Self::Refused(refusal) => refusal["message"].as_str().map(str::to_owned),
            _ => None,
        }
    }

    fn into_failure(self) -> Value {
        let error = "orchestration_error";
        match self {
            Self::Refused(refusal) => refusal,
            Self::NotStarted => failure(
                error,
                &format!(
                    "The linked environment answered a reachability check, then did not start a session. It may be waking up or restarting. {NOTHING_SENT}"
                ),
            ),
            Self::ReplyLost => failure(
                error,
                &format!(
                    "The connection to the linked environment dropped before its reply arrived. {OUTCOME_UNKNOWN}"
                ),
            ),
            Self::Gateway { status, sent } => failure(
                error,
                &format!(
                    "The linked environment's address answered HTTP {status} instead of T3 Code. That is usually a tunnel or proxy in front of it reporting that T3 Code there is down, restarting, or took too long. {}",
                    if sent { OUTCOME_UNKNOWN } else { NOTHING_SENT }
                ),
            ),
            Self::Link(link) => match link.reason {
                "unreachable" => failure(
                    error,
                    &format!(
                        "{} It may be offline or asleep, or its address may have changed, and the call did not run there. Retrying right away rarely helps: go on with other work and try again later, or tell the user it is unreachable.",
                        link.message
                    ),
                ),
                "unknown_link" => failure("invalid_request", &link.message),
                "expired" | "incompatible" => failure("capability_denied", &link.message),
                _ => failure(error, &link.message),
            },
        }
    }
}

/// A peer whose links are off. Not final: a task there resumes once they are on.
fn links_off_there() -> Broken {
    Broken::refused(
        "orchestration_error",
        "The linked environment has linked environments turned off, by its organization's policy or, on an older version, in its Settings → Labs.",
    )
}

/// One MCP session per peer and address, reused across calls. The peer keeps sessions in memory,
/// so a restart there answers 404 and a new one starts.
static SESSIONS: LazyLock<Mutex<HashMap<String, String>>> = LazyLock::new(Mutex::default);

fn sessions() -> std::sync::MutexGuard<'static, HashMap<String, String>> {
    SESSIONS.lock().unwrap_or_else(PoisonError::into_inner)
}

type Headers = Vec<(&'static str, String)>;

fn post(peer: &Resolved, body: &Value, headers: &Headers) -> reqwest::RequestBuilder {
    let mut request = super::http()
        .post(format!("{}/mcp", peer.url))
        .header("accept", "application/json, text/event-stream")
        .header("content-type", "application/json")
        .bearer_auth(&peer.token)
        .body(body.to_string());
    for (name, value) in headers {
        request = request.header(*name, value);
    }
    request
}

fn header<'a>(response: &'a reqwest::Response, name: &str) -> Option<&'a str> {
    response.headers().get(name).and_then(|v| v.to_str().ok())
}

/// A peer that renews a used link says when it now ends; one that does not sends nothing.
async fn record_expiry(state: &SharedState, peer: &Resolved, response: &reqwest::Response) {
    let Some(expires_at) =
        header(response, LINK_EXPIRES_AT_HEADER).and_then(crate::time::parse_iso)
    else {
        return;
    };
    if expires_at != peer.link.expires_at {
        super::record_expiry(state, &peer.link.environment_id, expires_at).await;
    }
}

async fn handshake(
    state: &SharedState,
    peer: &Resolved,
    limit: &Headers,
) -> Result<String, Broken> {
    let started = post(
        peer,
        &json!({
            "jsonrpc": "2.0",
            "id": 0,
            "method": "initialize",
            "params": {
                "protocolVersion": PROTOCOL_VERSION,
                "capabilities": {},
                "clientInfo": {"name": "t3code-peer", "version": "1"},
            },
        }),
        limit,
    )
    .send()
    .await
    .map_err(|_| Broken::NotStarted)?;
    let status = started.status().as_u16();
    if status == 403 {
        return Err(links_off_there());
    }
    if status >= 500 {
        return Err(Broken::Gateway {
            status,
            sent: false,
        });
    }
    if status == 401 {
        return Err(Broken::refused("capability_denied", NO_LONGER_ACCEPTED));
    }
    let session = header(&started, "mcp-session-id").map(str::to_owned);
    let Some(session) = session.filter(|_| status == 200) else {
        return Err(Broken::refused(
            "orchestration_error",
            &format!("The linked environment refused to start an MCP session (HTTP {status})."),
        ));
    };
    record_expiry(state, peer, &started).await;
    let mut headers = limit.clone();
    headers.extend(session_headers(&session));
    let notified = post(
        peer,
        &json!({"jsonrpc": "2.0", "method": "notifications/initialized"}),
        &headers,
    )
    .send()
    .await
    .map_err(|_| Broken::NotStarted)?;
    match notified.status().as_u16() {
        status @ 500.. => Err(Broken::Gateway {
            status,
            sent: false,
        }),
        _ => Ok(session),
    }
}

/// Only the handshake is bounded: a forwarded tool call may wait for minutes.
async fn open_session(
    state: &SharedState,
    peer: &Resolved,
    limit: &Headers,
) -> Result<String, Broken> {
    tokio::time::timeout(
        super::probe_timeout(&peer.url),
        handshake(state, peer, limit),
    )
    .await
    .unwrap_or(Err(Broken::NotStarted))
}

fn session_headers(session: &str) -> Headers {
    vec![
        ("mcp-session-id", session.to_owned()),
        ("mcp-protocol-version", PROTOCOL_VERSION.to_owned()),
    ]
}

/// The body of an MCP response: JSON, or a single server-sent event carrying JSON.
fn response_json(event_stream: bool, text: String) -> String {
    if !event_stream {
        return text;
    }
    text.split('\n')
        .filter_map(|line| line.strip_prefix("data:"))
        .map(str::trim)
        .collect()
}

/// The tool's own answer: its result, or its refusal with the peer's code.
fn read_answer(text: &str) -> Result<Result<Value, Value>, Broken> {
    let shape = || {
        Broken::refused(
            "orchestration_error",
            "The linked environment answered in an unexpected shape.",
        )
    };
    let body: Value = serde_json::from_str(text).map_err(|_| shape())?;
    if !body.is_object() {
        return Err(shape());
    }
    if let Some(error) = body.get("error").filter(|error| !error.is_null()) {
        let message = error["message"].as_str().ok_or_else(shape)?;
        return Ok(Err(failure("invalid_request", message)));
    }
    let Some(result) = body.get("result").filter(|result| !result.is_null()) else {
        return Err(Broken::refused(
            "orchestration_error",
            "The linked environment returned no result.",
        ));
    };
    let content: String = result["content"]
        .as_array()
        .ok_or_else(shape)?
        .iter()
        .filter_map(|part| part["text"].as_str())
        .collect();
    if result["isError"] == true {
        let refused = serde_json::from_str::<Value>(&content).ok();
        let kept = refused.as_ref().and_then(|refused| {
            let code = refused["code"].as_str()?;
            Some((
                FAILURE_CODES.contains(&code).then_some(code)?,
                refused["message"].as_str()?,
            ))
        });
        return Ok(Err(match kept {
            Some((code, message)) => failure(code, message),
            None if content.is_empty() => failure(
                "orchestration_error",
                "The linked environment refused the call.",
            ),
            None => failure("orchestration_error", &content),
        }));
    }
    serde_json::from_str::<Value>(&content)
        .ok()
        .filter(Value::is_object)
        .map(Ok)
        .ok_or_else(|| {
            Broken::refused(
                "orchestration_error",
                "The linked environment's answer did not match this version. Update both environments.",
            )
        })
}

async fn run(state: &SharedState, input: &Call<'_>) -> Result<Result<Value, Value>, Broken> {
    let peer = super::resolve(state, input.environment_id)
        .await
        .map_err(Broken::Link)?;
    let limit: Headers = vec![(
        MODE_LIMIT_HEADER,
        format!(
            "{}/{}",
            input.limits.runtime_mode, input.limits.interaction_mode
        ),
    )];
    let key = format!("{} {}", input.environment_id, peer.url);
    let known = sessions().get(&key).cloned();
    let session = match known {
        Some(session) => session,
        None => {
            let opened = open_session(state, &peer, &limit).await?;
            sessions().insert(key.clone(), opened.clone());
            opened
        }
    };
    let mut headers = limit.clone();
    if let Some(sender) = &input.sender {
        let title: String = sender.title.chars().take(SENDER_TITLE_MAX_LENGTH).collect();
        let parts = [&sender.environment_id, &sender.thread_id, &title]
            .map(|part| encode_uri_component(part));
        headers.push((SENDER_THREAD_HEADER, parts.join("/")));
    }
    // The peer keeps the name this environment paired with; this one follows a rename.
    headers.push((
        LINK_LABEL_HEADER,
        encode_uri_component(&format!(
            "{}{}",
            super::CLIENT_NAME_PREFIX,
            state.descriptor()["label"].as_str().unwrap_or_default()
        )),
    ));
    let body = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "tools/call",
        "params": {"name": input.tool, "arguments": input.arguments},
    });
    let call_once = async |session: &str| {
        let mut headers = headers.clone();
        headers.extend(session_headers(session));
        post(&peer, &body, &headers)
            .send()
            .await
            .map_err(|_| Broken::ReplyLost)
    };
    let mut response = call_once(&session).await?;
    if response.status() == 404 {
        let renewed = open_session(state, &peer, &limit).await?;
        sessions().insert(key, renewed.clone());
        response = call_once(&renewed).await?;
    }
    match response.status().as_u16() {
        200 => {}
        401 => {
            return Err(Broken::refused("capability_denied", NO_LONGER_ACCEPTED));
        }
        403 => return Err(links_off_there()),
        status @ 500.. => return Err(Broken::Gateway { status, sent: true }),
        status => {
            return Err(Broken::refused(
                "orchestration_error",
                &format!("The linked environment answered HTTP {status}."),
            ));
        }
    }
    record_expiry(state, &peer, &response).await;
    let event_stream =
        header(&response, "content-type").is_some_and(|kind| kind.contains("text/event-stream"));
    let text = response.text().await.map_err(|_| Broken::ReplyLost)?;
    read_answer(&response_json(event_stream, text))
}

/// Calls a tool on the peer. A refusal is still an answer: the link works, so only this call
/// fails.
pub async fn call(state: &SharedState, input: Call<'_>) -> Result<Value, Value> {
    match run(state, &input).await {
        Ok(answer) => {
            super::record_outcome(state, input.environment_id, None).await;
            answer
        }
        Err(broken) => {
            if let Some(message) = broken.recorded() {
                super::record_outcome(state, input.environment_id, Some(message)).await;
            }
            Err(broken.into_failure())
        }
    }
}
