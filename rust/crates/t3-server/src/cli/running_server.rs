//! Changes made through the server that runs on a home, or in its place (`cli/runningServer.ts`).

use std::time::Duration;

use serde_json::Value;

use crate::auth::{ClientMetadata, NewSession, SessionMethod};
use crate::ownership::{Ownership, OwnershipError};

use super::Failure;
use super::home::Home;

const SESSION_TTL_MS: i64 = 120_000;
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

/// `readPersistedServerRuntimeState`: what the last server on this home wrote down.
pub fn runtime_state(state_dir: &std::path::Path) -> Option<Value> {
    crate::ownership::read_runtime_state(&state_dir.join("server-runtime.json"))
        .filter(|state| state["version"] == 1 && state["origin"].is_string())
}

/// `readLiveServerRuntimeState`: the same, while that server lives.
pub fn live_runtime_state(state_dir: &std::path::Path) -> Option<Value> {
    runtime_state(state_dir).filter(|state| {
        state["pid"]
            .as_u64()
            .is_some_and(crate::ownership::is_pid_alive)
    })
}

/// A client of the server at `origin`, signed in as a session that ends with it.
pub struct ServerClient<'a> {
    home: &'a Home,
    origin: String,
    token: String,
    session_id: String,
    http: reqwest::Client,
}

/// How a request failed.
#[derive(Debug)]
pub enum CallError {
    /// It never reached a server.
    NotConnected,
    /// It was sent, and nothing came back.
    Unanswered,
    /// The server refused it.
    Refused { status: u16, body: Value },
    /// The command failed on its own between two requests.
    Failed(Failure),
}

impl From<Failure> for CallError {
    fn from(failure: Failure) -> Self {
        Self::Failed(failure)
    }
}

impl<'a> ServerClient<'a> {
    pub fn sign_in(home: &'a Home, origin: &str, scopes: &[&str]) -> Result<Self, Failure> {
        let scopes: Vec<String> = scopes.iter().map(|scope| (*scope).to_owned()).collect();
        let session = home.db.write(|connection| {
            home.auth.issue(
                connection,
                &NewSession {
                    subject: "cli",
                    scopes: &scopes,
                    method: SessionMethod::Bearer,
                    client: &ClientMetadata {
                        label: Some("t3 cli".into()),
                        device_type: Some("bot".into()),
                        ..ClientMetadata::default()
                    },
                    runtime_mode_ceiling: None,
                    peer_link: false,
                    proof_key: None,
                    ttl_ms: Some(SESSION_TTL_MS),
                },
            )
        })?;
        Ok(Self {
            home,
            origin: origin.to_owned(),
            token: session.token,
            session_id: session.session_id,
            http: crate::http_client::builder()
                .timeout(REQUEST_TIMEOUT)
                .build()
                .map_err(|error| Failure::error("HttpClientError", error))?,
        })
    }

    pub async fn send(
        &self,
        method: reqwest::Method,
        path: &str,
        body: Option<&Value>,
    ) -> Result<Value, CallError> {
        let mut request = self
            .http
            .request(method, format!("{}{path}", self.origin))
            .bearer_auth(&self.token)
            .header(t3_protocol::http::ORCHESTRATION_PROTOCOL_HEADER, "2");
        if let Some(body) = body {
            request = request.json(body);
        }
        let response = request.send().await.map_err(|error| {
            if error.is_connect() {
                CallError::NotConnected
            } else {
                CallError::Unanswered
            }
        })?;
        let status = response.status();
        let body = response.bytes().await.map_err(|_| CallError::Unanswered)?;
        let body: Value = serde_json::from_slice(&body).unwrap_or_default();
        if status.is_success() {
            Ok(body)
        } else {
            Err(CallError::Refused {
                status: status.as_u16(),
                body,
            })
        }
    }
}

impl Drop for ServerClient<'_> {
    fn drop(&mut self) {
        // The session ends by itself soon enough when this fails.
        let _ = self.home.db.write(|connection| {
            crate::host::access::revoke_client_session(connection, None, &self.session_id)
        });
    }
}

/// The failure in one line, for the log.
pub fn describe(error: &CallError) -> String {
    match error {
        CallError::NotConnected | CallError::Unanswered => {
            "HttpClientError: Transport error".into()
        }
        CallError::Refused { status, body } => match refusal(*status, body) {
            Failure::Error { tag, message } => format!("{tag}: {message}"),
            _ => format!("HTTP {status}"),
        },
        CallError::Failed(_) => "The command failed.".into(),
    }
}

/// A refusal under the name and words the server gave it.
pub fn refusal(status: u16, body: &Value) -> Failure {
    let known = |key: &str| body[key].as_str().map(str::to_owned);
    let message = known("message")
        .or_else(|| known("reason"))
        .or_else(|| known("code"));
    Failure::error(
        known("_tag").unwrap_or_else(|| "HttpClientError".into()),
        message.unwrap_or_else(|| format!("StatusCode: non 2xx status code ({status})")),
    )
}

/// `changeState`: asks the running server to make a change, so its clients see it. With no server,
/// makes it here under the ownership lock, so none starts midway.
pub async fn change_state<T>(
    home: &Home,
    scopes: &[&str],
    via_server: impl AsyncFnOnce(&ServerClient<'_>) -> Result<T, CallError>,
    locally: impl AsyncFnOnce() -> Result<T, Failure>,
) -> Result<T, Failure> {
    let state_dir = &home.config.state_dir;
    let mut unreachable = None;
    if let Some(running) = live_runtime_state(state_dir) {
        let origin = running["origin"].as_str().unwrap_or_default().to_owned();
        let client = ServerClient::sign_in(home, &origin, scopes)?;
        match via_server(&client).await {
            Ok(value) => return Ok(value),
            Err(CallError::Refused { status, body }) => return Err(refusal(status, &body)),
            Err(CallError::Failed(failure)) => return Err(failure),
            // Once connected, the server may have made the change; writing it again could repeat it.
            Err(CallError::Unanswered) => {
                return Err(Failure::error(
                    "RunningServerNoReplyError",
                    format_args!(
                        "The T3 Code server at {origin} did not reply, so the change may or may \
                         not have been made. Check the current state before you retry."
                    ),
                ));
            }
            // The lock decides whether one still runs.
            Err(CallError::NotConnected) => unreachable = Some(origin),
        }
    }
    let owned = Ownership::acquire(state_dir).map_err(|error| match (&error, unreachable) {
        (OwnershipError::AlreadyRunning(_), Some(origin)) => Failure::error(
            "RunningServerUnreachableError",
            format_args!(
                "The T3 Code server at {origin} is running but refused the connection, so nothing \
                 was changed. Retry, or restart the server and retry."
            ),
        ),
        (OwnershipError::AlreadyRunning(_), None) => {
            Failure::error("ServerAlreadyRunningError", error)
        }
        (OwnershipError::Failed { .. }, _) => Failure::error("ServerOwnershipError", error),
    })?;
    let value = locally().await?;
    // The lock proves the recorded server is gone.
    let _ = std::fs::remove_file(state_dir.join("server-runtime.json"));
    drop(owned);
    Ok(value)
}
