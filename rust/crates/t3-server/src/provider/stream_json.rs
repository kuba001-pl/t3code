//! The Claude Code CLI's stream-json transport, as the Claude Agent SDK drives it: one JSON
//! message per line both ways. The host sends user messages and `control_request`s
//! (`initialize`, `interrupt`, `set_model`, `set_permission_mode`, `mcp_set_servers`…) and answers
//! the CLI's own control requests (`can_use_tool`, `hook_callback`) with `control_response`s.

use std::collections::HashMap;
use std::path::Path;
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use serde_json::{Value, json};
use tokio::io::{AsyncWriteExt, BufReader};
use tokio::process::{ChildStdin, Command};
use tokio::sync::{Mutex, mpsc, oneshot};

use super::child::{GroupChild, next_line};

#[derive(Debug, thiserror::Error)]
pub enum StreamError {
    #[error("failed to start Claude Code: {0}")]
    Spawn(std::io::Error),
    #[error("Claude Code exited")]
    Closed,
    #[error("Claude Code refused the request: {0}")]
    Refused(String),
}

/// What the CLI sends that is not an answer to one of our control requests. `None` on the
/// channel means the process ended.
pub type Inbound = mpsc::UnboundedReceiver<Value>;

type Waiters = Arc<std::sync::Mutex<HashMap<String, oneshot::Sender<Result<Value, StreamError>>>>>;

pub struct StreamJsonClient {
    stdin: Mutex<Option<ChildStdin>>,
    child: Mutex<GroupChild>,
    waiters: Waiters,
}

const CLAUDE_HOST_SESSION_VARIABLES: &[&str] = &[
    "CLAUDECODE",
    "CLAUDE_CODE_SESSION_ID",
    "CLAUDE_CODE_HOST_SESSION_ID",
    "CLAUDE_CODE_CHILD_SESSION",
    "CLAUDE_CODE_SESSION_ATTENDED",
    "CLAUDE_CODE_MESSAGING_SOCKET",
    "CLAUDE_CODE_MESSAGING_TOKEN",
    "CLAUDE_CODE_EXECPATH",
    "CLAUDE_CODE_DESKTOP_APP_VERSION",
    "CLAUDE_EFFORT",
    "CLAUDE_PID",
    "CLAUDE_AGENT_SDK_VERSION",
];

/// The SDK's `Math.random().toString(36).substring(2, 15)`: up to 13 base-36 digits.
fn request_id() -> String {
    const DIGITS: &[u8] = b"0123456789abcdefghijklmnopqrstuvwxyz";
    let mut bits = uuid::Uuid::new_v4().as_u128();
    let mut id = String::with_capacity(13);
    for _ in 0..13 {
        id.push(DIGITS[(bits % 36) as usize] as char);
        bits /= 36;
    }
    let trimmed = id.trim_end_matches('0');
    if trimmed.is_empty() {
        "0".to_owned()
    } else {
        trimmed.to_owned()
    }
}

impl StreamJsonClient {
    pub fn spawn(
        binary: &str,
        args: &[String],
        cwd: &Path,
        env: &[(String, String)],
    ) -> Result<(Arc<Self>, Inbound), StreamError> {
        let mut command = Command::new(binary);
        command.args(args).current_dir(cwd);
        // `mergeClaudeProcessEnvironment`: a claude spawned with a launching Claude Code
        // session's variables would act as part of that session.
        for name in CLAUDE_HOST_SESSION_VARIABLES {
            command.env_remove(name);
        }
        command
            .env_remove("ELECTRON_RUN_AS_NODE")
            .env_remove("FORCE_CODE_TERMINAL")
            .env("CLAUDE_CODE_ENTRYPOINT", "t3-code")
            .envs(env.iter().map(|(k, v)| (k.as_str(), v.as_str())))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = GroupChild::spawn(&mut command).map_err(StreamError::Spawn)?;
        let stdin = child.inner().stdin.take().ok_or(StreamError::Closed)?;
        let stdout = child.inner().stdout.take().ok_or(StreamError::Closed)?;
        if let Some(stderr) = child.inner().stderr.take() {
            tokio::spawn(async move {
                let mut reader = BufReader::new(stderr);
                let mut buffer = Vec::new();
                while let Some(line) = next_line(&mut reader, &mut buffer).await {
                    eprintln!("claude: {line}");
                }
            });
        }
        let waiters: Waiters = Arc::default();
        let (tx, rx) = mpsc::unbounded_channel();
        let reader_waiters = waiters.clone();
        tokio::spawn(async move {
            let mut reader = BufReader::new(stdout);
            let mut buffer = Vec::new();
            while let Some(line) = next_line(&mut reader, &mut buffer).await {
                let Ok(message) = serde_json::from_str::<Value>(&line) else {
                    continue;
                };
                if message["type"] == "control_response" {
                    let response = &message["response"];
                    let id = response["request_id"]
                        .as_str()
                        .unwrap_or_default()
                        .to_owned();
                    let waiter = reader_waiters
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .remove(&id);
                    if let Some(waiter) = waiter {
                        let result = if response["subtype"] == "success" {
                            Ok(response.get("response").cloned().unwrap_or(Value::Null))
                        } else {
                            Err(StreamError::Refused(
                                response["error"].as_str().unwrap_or("error").to_owned(),
                            ))
                        };
                        let _ = waiter.send(result);
                        continue;
                    }
                }
                let _ = tx.send(message);
            }
            reader_waiters
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clear();
        });
        Ok((
            Arc::new(Self {
                stdin: Mutex::new(Some(stdin)),
                child: Mutex::new(child),
                waiters,
            }),
            rx,
        ))
    }

    pub async fn send(&self, message: &Value) -> Result<(), StreamError> {
        let mut line = message.to_string();
        line.push('\n');
        let mut guard = self.stdin.lock().await;
        let stdin = guard.as_mut().ok_or(StreamError::Closed)?;
        stdin
            .write_all(line.as_bytes())
            .await
            .map_err(|_| StreamError::Closed)?;
        stdin.flush().await.map_err(|_| StreamError::Closed)
    }

    /// Sends a control request and waits for its answer.
    pub async fn control(&self, request: Value) -> Result<Value, StreamError> {
        let id = request_id();
        let (tx, rx) = oneshot::channel();
        self.waiters
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(id.clone(), tx);
        self.send(&json!({"request_id": id, "type": "control_request", "request": request}))
            .await?;
        rx.await.map_err(|_| StreamError::Closed)?
    }

    /// Answers one of the CLI's control requests.
    pub async fn respond(&self, request_id: &str, response: Value) -> Result<(), StreamError> {
        self.send(&json!({"type": "control_response", "response": {
            "subtype": "success", "request_id": request_id, "response": response}}))
            .await
    }

    /// Ends input and lets the CLI exit on its own, killing it after a grace period; its
    /// process group goes with it (`spawnClaudeProcessGroup`).
    pub async fn close(&self) {
        self.stdin.lock().await.take();
        self.child
            .lock()
            .await
            .stop(false, Duration::from_secs(5))
            .await;
    }

    pub async fn kill(&self) {
        self.child.lock().await.kill().await;
    }
}
