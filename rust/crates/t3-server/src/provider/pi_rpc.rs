//! Pi's RPC transport (`packages/provider-pi/src/server/rpc.ts`): one JSON record per line on
//! stdio. Requests carry `t3-N` ids and come back as `response` records with the same id;
//! everything else (agent events, extension UI requests, prompt acknowledgements) is an event.

use std::collections::HashMap;
use std::path::Path;
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Weak};
use std::time::Duration;

use serde_json::{Value, json};
use tokio::io::{AsyncWriteExt, BufReader};
use tokio::process::{ChildStdin, Command};
use tokio::sync::{Mutex, mpsc, oneshot};

use super::child::{GroupChild, next_line};
use crate::agent_scope::Unit;

const READ_FAILED: &str = "Pi RPC read failed: ";
/// How long a process whose output ended may take to tell its exit code.
const EXIT_GRACE: Duration = Duration::from_millis(250);

/// `TERMINATION_GRACE`: SIGTERM to the group, then SIGKILL.
const TERMINATION_GRACE: Duration = Duration::from_secs(1);
/// `PI_ERROR_DETAIL_MAX_CHARS`.
const ERROR_DETAIL_MAX_CHARS: usize = 200;

type Waiters = Arc<std::sync::Mutex<Pending>>;

#[derive(Default)]
struct Pending {
    waiting: HashMap<String, oneshot::Sender<Result<Value, String>>>,
    /// Why Pi's output ended.
    closed: Option<String>,
}

pub struct PiClient {
    stdin: Mutex<Option<ChildStdin>>,
    child: Arc<Mutex<GroupChild>>,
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

/// `describePiStdoutClosure`: Pi may exit during its imports without any protocol output.
/// Dropping the client ends Pi, so its reader only borrows the process.
async fn why_closed(child: &Weak<Mutex<GroupChild>>) -> String {
    let exit = async {
        loop {
            let child = child.upgrade()?;
            if let Ok(mut child) = child.try_lock()
                && let Some(status) = child.inner().try_wait().transpose()
            {
                return status.ok().and_then(|status| status.code());
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    };
    match tokio::time::timeout(EXIT_GRACE, exit).await {
        Ok(Some(code)) => format!("{READ_FAILED}pi process exited with code {code}."),
        _ => format!("{READ_FAILED}pi process closed stdout."),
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
        let child = Arc::new(Mutex::new(child));
        let waiters: Waiters = Arc::default();
        let (tx, rx) = mpsc::unbounded_channel();
        let (reader_waiters, reader_child) = (waiters.clone(), Arc::downgrade(&child));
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
                    && let Some(waiter) = super::lock(&reader_waiters).waiting.remove(id)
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
            let reason = why_closed(&reader_child).await;
            let mut pending = super::lock(&reader_waiters);
            for (_, waiter) in pending.waiting.drain() {
                let _ = waiter.send(Err(reason.clone()));
            }
            pending.closed = Some(reason);
        });
        Ok((
            Arc::new(Self {
                stdin: Mutex::new(Some(stdin)),
                child,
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
        let (tx, mut rx) = oneshot::channel();
        {
            let mut pending = super::lock(&self.waiters);
            if let Some(reason) = &pending.closed {
                return Err(reason.clone());
            }
            pending.waiting.insert(id.clone(), tx);
        }
        if let Err(error) = self.send(&record).await {
            // An input that broke because Pi ended tells less than how it ended.
            let ended = tokio::time::timeout(EXIT_GRACE * 2, &mut rx).await;
            super::lock(&self.waiters).waiting.remove(&id);
            return match ended {
                Ok(Ok(Err(reason))) => Err(reason),
                _ => Err(error),
            };
        }
        let operation = record["type"].as_str().unwrap_or("request").to_owned();
        match tokio::time::timeout(timeout, rx).await {
            Ok(Ok(result)) => result.map_err(|detail| {
                if detail.starts_with(READ_FAILED) {
                    detail
                } else {
                    format!("Pi RPC {operation} failed: {detail}")
                }
            }),
            Ok(Err(_)) => Err(format!("Pi RPC {operation} failed: the process exited.")),
            Err(_) => {
                super::lock(&self.waiters).waiting.remove(&id);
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

#[cfg(test)]
mod tests {
    use super::*;

    /// The user sees this text when Pi cannot start.
    #[tokio::test]
    async fn a_request_names_the_exit_code_of_a_pi_that_ended() {
        let args = ["-c".to_owned(), "read -r _; exit 7".to_owned()];
        let folder = std::env::temp_dir();
        let (pi, _events) = PiClient::spawn("/bin/sh", &args, &folder, &[], &[], None).unwrap();
        let ended = "Pi RPC read failed: pi process exited with code 7.";
        for _ in 0..2 {
            let answer = pi
                .request(json!({"type": "get_state"}), Duration::from_secs(5))
                .await;
            assert_eq!(answer.unwrap_err(), ended);
        }
    }
}
