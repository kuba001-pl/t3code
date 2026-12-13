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

fn request_id() -> String {
    uuid::Uuid::new_v4().simple().to_string()[..11].to_owned()
}

impl StreamJsonClient {
    pub fn spawn(
        binary: &str,
        args: &[String],
        cwd: &Path,
        env: &[(String, String)],
    ) -> Result<(Arc<Self>, Inbound), StreamError> {
        let mut command = Command::new(binary);
        command
            .args(args)
            .current_dir(cwd)
            .envs(env.iter().map(|(k, v)| (k.as_str(), v.as_str())))
            // The SDK marks its child as an SDK session; a nested Claude Code would otherwise
            // inherit an outer session's identity.
            .env("CLAUDE_CODE_ENTRYPOINT", "sdk-ts")
            .env_remove("CLAUDECODE")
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
