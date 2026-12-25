//! Pi's RPC transport (`packages/provider-pi/src/server/rpc.ts`): one JSON record per line on
//! stdio. Requests carry `t3-N` ids and come back as `response` records with the same id;
//! everything else (agent events, extension UI requests, prompt acknowledgements) is an event.

use std::collections::HashMap;
use std::path::Path;
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use serde_json::{Value, json};
use tokio::io::{AsyncWriteExt, BufReader};
use tokio::process::{ChildStdin, Command};
use tokio::sync::{Mutex, mpsc, oneshot};

use super::child::{GroupChild, next_line};
use crate::agent_scope::Unit;

const READ_FAILED: &str = "Pi RPC read failed: pi process closed stdout.";

/// `TERMINATION_GRACE`: SIGTERM to the group, then SIGKILL.
const TERMINATION_GRACE: Duration = Duration::from_secs(1);
/// `PI_ERROR_DETAIL_MAX_CHARS`.
const ERROR_DETAIL_MAX_CHARS: usize = 200;

type Waiters = Arc<std::sync::Mutex<HashMap<String, oneshot::Sender<Result<Value, String>>>>>;

pub struct PiClient {
    stdin: Mutex<Option<ChildStdin>>,
    child: Mutex<GroupChild>,
    waiters: Waiters,
    next_id: AtomicU64,
}

fn summarize(error: &Value) -> String {
    let text = match error {
        Value::String(text) => text.clone(),
        Value::Null => return "unknown error".into(),
        other => other.to_string(),
    };
    if text.chars().count() > ERROR_DETAIL_MAX_CHARS {
        format!(
            "{}…",
            text.chars()
                .take(ERROR_DETAIL_MAX_CHARS)
                .collect::<String>()
        )
    } else {
        text
    }
}

impl PiClient {
    /// Starts Pi as its own process-group leader. The receiver ends when stdout closes.
    pub fn spawn(
        binary: &str,
        args: &[String],
        cwd: &Path,
        env: &[(String, String)],
        env_remove: &[&str],
        unit: Option<Unit>,
    ) -> std::io::Result<(Arc<Self>, mpsc::UnboundedReceiver<Value>)> {
        let mut command = Command::new(binary);
        command.args(args).current_dir(cwd);
        for name in env_remove {
            command.env_remove(name);
        }
        command
            .envs(env.iter().map(|(k, v)| (k.as_str(), v.as_str())))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = GroupChild::spawn_in(&mut command, unit)?;
        let closed = || std::io::Error::other("Pi's stdio is not available");
        let stdin = child.inner().stdin.take().ok_or_else(closed)?;
        let stdout = child.inner().stdout.take().ok_or_else(closed)?;
        if let Some(stderr) = child.inner().stderr.take() {
            // Only lengths are logged: stderr can carry prompts or credentials.
            tokio::spawn(async move {
                let mut reader = BufReader::new(stderr);
                let mut buffer = Vec::new();
                while next_line(&mut reader, &mut buffer).await.is_some() {}
            });
        }
        let waiters: Waiters = Arc::default();
        let (tx, rx) = mpsc::unbounded_channel();
        let reader_waiters = waiters.clone();
        tokio::spawn(async move {
            let mut reader = BufReader::new(stdout);
            let mut buffer = Vec::new();
            while let Some(line) = next_line(&mut reader, &mut buffer).await {
                let Ok(record) = serde_json::from_str::<Value>(&line) else {
                    continue;
                };
                if !record.is_object() {
                    continue;
                }
                if record["type"] == "response"
                    && let Some(id) = record["id"].as_str()
                    && let Some(waiter) = super::lock(&reader_waiters).remove(id)
                {
                    let result = if record["success"] == true {
                        Ok(record.get("data").cloned().unwrap_or(Value::Null))
                    } else {
                        Err(summarize(&record["error"]))
                    };
                    let _ = waiter.send(result);
                    continue;
                }
                // Responses keep routing after the event receiver is dropped (status probes).
                let _ = tx.send(record);
            }
            for (_, waiter) in super::lock(&reader_waiters).drain() {
                let _ = waiter.send(Err(READ_FAILED.into()));
            }
        });
        Ok((
            Arc::new(Self {
                stdin: Mutex::new(Some(stdin)),
                child: Mutex::new(child),
                waiters,
                next_id: AtomicU64::new(0),
            }),
            rx,
        ))
    }

    pub async fn send(&self, record: &Value) -> Result<(), String> {
        let mut line = serde_json::to_string(record).map_err(|error| error.to_string())?;
        line.push('\n');
        let mut stdin = self.stdin.lock().await;
        let pipe = stdin
            .as_mut()
            .ok_or_else(|| "Pi RPC write failed: the process exited.".to_owned())?;
        pipe.write_all(line.as_bytes())
            .await
            .map_err(|error| format!("Pi RPC write failed: {error}"))?;
        pipe.flush()
            .await
            .map_err(|error| format!("Pi RPC write failed: {error}"))
    }

    /// Sends `record` with the next `t3-N` id and waits for its response's `data`.
    pub async fn request(&self, mut record: Value, timeout: Duration) -> Result<Value, String> {
        let id = format!("t3-{}", self.next_id.fetch_add(1, Ordering::Relaxed));
        record["id"] = json!(id);
        let (tx, rx) = oneshot::channel();
        super::lock(&self.waiters).insert(id.clone(), tx);
        if let Err(error) = self.send(&record).await {
            super::lock(&self.waiters).remove(&id);
            return Err(error);
        }
        let operation = record["type"].as_str().unwrap_or("request").to_owned();
        match tokio::time::timeout(timeout, rx).await {
            Ok(Ok(result)) => result.map_err(|detail| {
                if detail == READ_FAILED {
                    detail
                } else {
                    format!("Pi RPC {operation} failed: {detail}")
                }
            }),
            Ok(Err(_)) => Err(format!("Pi RPC {operation} failed: the process exited.")),
            Err(_) => {
                super::lock(&self.waiters).remove(&id);
                Err(format!(
                    "Pi RPC {operation} failed: timed out after {}ms.",
                    timeout.as_millis()
                ))
            }
        }
    }

    /// Whether Pi's process ended, waiting briefly: its output closes before it does.
    pub async fn exited(&self) -> bool {
        for _ in 0..50 {
            if !matches!(self.child.lock().await.inner().try_wait(), Ok(None)) {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        false
    }

    /// SIGTERM to the group, a short grace, then SIGKILL.
    pub async fn terminate(&self) {
        self.child.lock().await.stop(true, TERMINATION_GRACE).await;
        self.stdin.lock().await.take();
    }
}
