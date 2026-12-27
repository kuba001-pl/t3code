//! A Muse Code host (`muse serve`) over MSP, the JSON-RPC line protocol `@muse-code/sdk`'s
//! `Connection` speaks: requests numbered from 1, commands carrying a client-minted `commandId`,
//! and the `initialize` / `initialized` handshake.

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use serde_json::{Map, Value, json};
use tokio::sync::mpsc;

use super::acp::{AcpClient, AcpError, Inbound, Spawn};
use crate::agent_scope::Agent;
use crate::orchestration::str_field;

/// `createMuseSdkHost`'s default startup deadline.
const STARTUP_TIMEOUT: Duration = Duration::from_secs(20);
/// The SDK's `shutdownTimeoutMs`.
const SHUTDOWN_GRACE: Duration = Duration::from_secs(10);

pub(crate) fn binary(config: &Value) -> String {
    str_field(config, "binaryPath")
        .map(str::trim)
        .filter(|path| !path.is_empty())
        .unwrap_or("muse")
        .to_owned()
}

/// `makeMuseEnvironment` under the instance's own variables (which still win).
pub(crate) fn environment(instance: &Value) -> Vec<(String, String)> {
    let mut env = vec![("MUSE_NO_AUTO_UPDATE".to_owned(), "1".to_owned())];
    env.extend(super::acp_flavor::instance_env(instance));
    env
}

/// `museServeArgs` for a session host.
pub(crate) fn session_args(runtime_mode: &str) -> Vec<String> {
    let mut args = vec!["serve".to_owned(), "--trust-workspace".to_owned()];
    if runtime_mode == "full-access" {
        args.push("--disable-sandbox".into());
    }
    args
}

/// `museServeArgs` for the read-only catalog host.
pub(crate) fn read_only_args() -> Vec<String> {
    [
        "serve",
        "--disable-shell",
        "--disable-write",
        "--no-session-log",
    ]
    .map(str::to_owned)
    .to_vec()
}

/// `createUuidV7Mint`: Muse session, command and turn ids.
pub(crate) fn mint() -> String {
    uuid::Uuid::now_v7().to_string()
}

pub(crate) fn approval_mode(runtime_mode: &str) -> &'static str {
    if runtime_mode == "full-access" {
        "allowAll"
    } else {
        "promptUnmatched"
    }
}

pub(crate) fn permission_profile(runtime_mode: &str) -> &'static str {
    match runtime_mode {
        "full-access" => ":unrestricted",
        "auto" => ":auto-review",
        _ => ":ask-me",
    }
}

pub(crate) struct MuseHost {
    pub client: Arc<AcpClient>,
    pub granted: Vec<String>,
    /// The folder Muse keeps its sessions in.
    pub home: Option<String>,
    pub inbound: mpsc::UnboundedReceiver<Inbound>,
}

impl MuseHost {
    /// Spawns `muse <args>` and completes the handshake (`createMuseSdkHost`).
    pub async fn start(
        binary: &str,
        args: &[String],
        cwd: &Path,
        env: &[(String, String)],
        read_only: bool,
        agent: Option<Agent<'_>>,
    ) -> Result<Self, String> {
        let (client, inbound) = AcpClient::spawn_with(&Spawn {
            command: binary,
            args,
            cwd,
            env: env.to_vec(),
            env_remove: vec!["META_API_KEY"],
            clean_env: false,
            watch: None,
            jsonrpc_member: true,
            log_label: "muse",
            agent,
        })
        .await
        .map_err(|error| error.to_string())?;
        client.number_requests_from(1);
        let params = json!({"clientInfo": {"name": "t3_code", "title": "T3 Code", "version": "1"},
            "capabilities": {"requestedCapabilities": if read_only { json!([]) } else { json!(["sessionMcp"]) }}});
        let initialized =
            tokio::time::timeout(STARTUP_TIMEOUT, client.request("initialize", params)).await;
        let result = match initialized {
            Ok(Ok(result)) => result,
            Ok(Err(error)) => {
                client.shutdown(SHUTDOWN_GRACE).await;
                return Err(error.to_string());
            }
            Err(_) => {
                client.shutdown(SHUTDOWN_GRACE).await;
                return Err("Muse SDK initialization timed out.".into());
            }
        };
        if result["schema"]["version"] != 1 {
            client.shutdown(SHUTDOWN_GRACE).await;
            return Err("Muse SDK returned an unsupported protocol envelope version.".into());
        }
        client
            .notify("initialized", Value::Null)
            .await
            .map_err(|error| error.to_string())?;
        let granted = result["grantedCapabilities"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .map(str::to_owned)
            .collect();
        Ok(Self {
            client,
            granted,
            home: str_field(&result, "museHome")
                .filter(|home| !home.is_empty())
                .map(str::to_owned),
            inbound,
        })
    }

    pub async fn close(&self) {
        self.client.shutdown(SHUTDOWN_GRACE).await;
    }
}

/// The adapter's `request`: `sessionId` first, the params, then (for a command) its `commandId`.
pub(crate) fn params(session_id: Option<&str>, params: Value, command_id: Option<&str>) -> Value {
    let mut out = Map::new();
    if let Some(session_id) = session_id {
        out.insert("sessionId".into(), json!(session_id));
    }
    if let Value::Object(params) = params {
        out.extend(params);
    }
    if let Some(command_id) = command_id {
        out.insert("commandId".into(), json!(command_id));
    }
    Value::Object(out)
}

/// The SDK's error for a request pending when the host's output ended.
pub(crate) const HOST_EOF: &str = "connection reached EOF";

/// Why a Muse request failed, in the adapter's words.
#[derive(Debug)]
pub(crate) struct RequestError {
    pub message: String,
    /// Muse no longer has the session.
    pub missing_session: bool,
    /// Muse admitted nothing, so the same command may be sent again.
    pub retryable: bool,
    /// Muse never answered, which fails its host.
    pub timed_out: bool,
}

impl From<String> for RequestError {
    fn from(message: String) -> Self {
        Self {
            message,
            missing_session: false,
            retryable: false,
            timed_out: false,
        }
    }
}

impl From<RequestError> for String {
    fn from(error: RequestError) -> Self {
        error.message
    }
}

/// `Muse <method> failed: <message>`, as the adapter words a rejected request. The SDK says
/// "connection is closed" for a request sent after the host went away, and "connection reached
/// EOF" for one the host died under.
pub(crate) fn failure(method: &str, error: &AcpError, closed_before: bool) -> RequestError {
    let reason = match error {
        AcpError::Rpc { data, .. } if !data["kind"].is_string() => {
            "MSP error response has no data.kind"
        }
        AcpError::Rpc { message, .. } => message,
        AcpError::Closed if closed_before => "connection is closed",
        AcpError::Closed => HOST_EOF,
        AcpError::Spawn(_) | AcpError::SignInRequired => "",
    };
    let mut failure = RequestError::from(if reason.is_empty() {
        format!("Muse {method} failed")
    } else {
        format!("Muse {method} failed: {reason}")
    });
    if let AcpError::Rpc { code, data, .. } = error {
        let kind = data["kind"].as_str().unwrap_or_default();
        failure.missing_session = matches!(kind, "sessionNotFound" | "notFound");
        failure.retryable = matches!(
            (*code, kind),
            (-32001, "overloaded") | (-32031, "backpressured")
        );
    }
    failure
}
