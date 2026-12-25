//! The Cursor SDK worker (`packages/provider-cursor/src/server/CursorAgentSdkProcessRunner.ts`).
//! The Cursor Agent SDK only runs in Node, so every Grok Build session and text generation goes
//! through one shared `__cursor-sdk-worker` process speaking NDJSON frames on stdio
//! (`CursorAgentSdkWorkerProtocol.ts`). The worker is T3's own `CursorAgentSdkWorker.ts`, bundled
//! with the SDK (`rust/node-worker`) and run on the bundled Node (`node_runtime`) the first time a
//! session or text generation needs it. Idle, the worker exits.

use std::collections::HashMap;
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::{ChildStdin, Command};
use tokio::sync::{mpsc, oneshot, watch};

use super::child::{GroupChild, next_line};
use super::lock;
use crate::agent_scope::{self, Agent};

const WORKER_CLOSE_TIMEOUT: Duration = Duration::from_secs(3);
const WORKER_EXIT_TIMEOUT: Duration = Duration::from_secs(2);
const MAX_STDERR_CHARS: usize = 8_192;

/// `SerializedRunnerFailure`: the SDK call that failed and its serialized error.
#[derive(Clone, Debug)]
pub struct WorkerFailure {
    pub method: String,
    pub cause: Value,
}

// The SDK maps backend details to codes like PRO_USER_USAGE_LIMIT or RATE_LIMITED.
fn usage_limit_code(code: &str) -> bool {
    let lower = code.to_ascii_lowercase();
    let word = |text: &str| {
        !text.is_empty() && text.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
    };
    lower == "resource_exhausted"
        || lower == "rate_limited"
        || lower == "rate_limited_changeable"
        || (lower.ends_with("_usage_limit") && word(&lower[..lower.len() - "_usage_limit".len()]))
        || lower == "_usage_limit"
        || ["_rate_limit", "_rate_limit_exceeded"]
            .iter()
            .any(|suffix| {
                lower
                    .strip_suffix(suffix)
                    .is_some_and(|stem| stem.is_empty() || word(stem))
            })
}

impl WorkerFailure {
    pub fn new(method: &str, message: impl Into<String>) -> Self {
        Self {
            method: method.to_owned(),
            cause: json!({"name": "Error", "message": message.into()}),
        }
    }

    /// `CursorAgentSdkRunnerError.message`.
    pub fn message(&self) -> String {
        format!("Cursor Agent SDK {} failed.", self.method)
    }

    /// `cursorSdkFailureMessage`.
    pub fn detailed_message(&self) -> String {
        let message = self.cause["message"].as_str().unwrap_or_default().trim();
        if message.is_empty() {
            return self.message();
        }
        let mut details = Vec::new();
        if let Some(code) = self.cause["code"].as_str()
            && !["", "error", "unknown"].contains(&code)
            && !message.contains(code)
        {
            details.push(code.to_owned());
        }
        if let Some(status) = self.cause["status"].as_f64() {
            details.push(if status.fract() == 0.0 && status.abs() < 1e15 {
                format!("HTTP {}", status as i64)
            } else {
                format!("HTTP {status}")
            });
        }
        let reason = if details.is_empty() {
            message.to_owned()
        } else {
            format!("{message} ({})", details.join(", "))
        };
        format!("Cursor Agent SDK {} failed: {reason}", self.method)
    }

    /// `isCursorUsageLimitError`.
    pub fn is_usage_limit(&self) -> bool {
        error_is_usage_limit(&self.cause)
    }

    /// `blockedInlineMcpServers`.
    pub fn blocked_mcp_servers(&self) -> Vec<String> {
        let mut current = &self.cause;
        for _ in 0..16 {
            if current["name"] == "InlineMcpServersBlockedError"
                && let Some(servers) = current["servers"].as_array()
            {
                return servers
                    .iter()
                    .filter_map(|server| server.as_str().map(str::to_owned))
                    .collect();
            }
            current = &current["cause"];
            if !current.is_object() {
                break;
            }
        }
        Vec::new()
    }

    /// `classifyCursorModelRejection`: an uncoded SDK model rejection.
    pub fn is_model_rejection(&self) -> bool {
        let kind = self.cause["sdkErrorKind"].as_str();
        (kind == Some("ConfigurationError") || self.cause["name"] == "ConfigurationError")
            && self.cause["message"]
                .as_str()
                .is_some_and(|message| message.starts_with("Cannot use this model:"))
    }

    /// The cause's `code`, as `makeProviderFailure` reads it.
    pub fn code(&self) -> Option<String> {
        self.cause["code"].as_str().map(str::to_owned)
    }
}

/// `isCursorUsageLimitError` over a serialized error.
pub fn error_is_usage_limit(error: &Value) -> bool {
    error["name"] == "RateLimitError"
        || error["status"].as_f64() == Some(429.0)
        || error["code"].as_str().is_some_and(usage_limit_code)
}

/// What the worker reports for a run.
pub enum RunItem {
    Delta(Value),
    StartupPhase(String),
    Done(Result<Value, WorkerFailure>),
}

type Pending = oneshot::Sender<Result<Value, WorkerFailure>>;

struct State {
    pending: HashMap<u64, (String, Pending)>,
    runs: HashMap<u64, mpsc::UnboundedSender<RunItem>>,
    shells: HashMap<u64, mpsc::UnboundedSender<Value>>,
    terminated: Option<Option<i32>>,
    stderr: String,
}

pub struct Worker {
    stdin: tokio::sync::Mutex<Option<ChildStdin>>,
    child: tokio::sync::Mutex<Option<GroupChild>>,
    state: Mutex<State>,
    next_id: AtomicU64,
    closing: AtomicBool,
    ended: watch::Sender<bool>,
}

fn exit_failure(method: &str, code: Option<i32>, stderr: &str) -> WorkerFailure {
    let detail = match code {
        Some(code) => format!("Cursor SDK worker exited unexpectedly (code {code})."),
        None => "Cursor SDK worker exited unexpectedly.".to_owned(),
    };
    let stderr = stderr.trim();
    let mut cause = json!({"name": "Error", "message": detail});
    if !stderr.is_empty() {
        cause["cause"] = json!({"name": "Error", "message": stderr});
    }
    WorkerFailure {
        method: method.to_owned(),
        cause,
    }
}

impl Worker {
    async fn spawn() -> Result<Arc<Self>, WorkerFailure> {
        // T3CODE_CURSOR_WORKER_ENTRY runs the worker from a Node server checkout (`bin.ts`/`bin.mjs`)
        // instead of the bundled worker; the parity harness uses it to run Node's exact entry.
        let (node, entry) = match std::env::var("T3CODE_CURSOR_WORKER_ENTRY")
            .ok()
            .filter(|entry| !entry.trim().is_empty())
        {
            Some(entry) => (None, std::path::PathBuf::from(entry)),
            None => {
                let runtime = crate::node_runtime::runtime()
                    .map_err(|message| WorkerFailure::new("worker.launch", message))?;
                let entry = runtime.worker("cursor-worker");
                if !entry.is_file() {
                    return Err(WorkerFailure::new(
                        "worker.launch",
                        "This T3 Code build does not include the Cursor SDK, so Grok Build cannot run.",
                    ));
                }
                (Some(runtime.node), entry)
            }
        };
        let node = std::env::var("T3CODE_CURSOR_NODE")
            .ok()
            .filter(|node| !node.trim().is_empty())
            .map(std::path::PathBuf::from)
            .or(node)
            .unwrap_or_else(|| "node".into());
        let agent = Agent {
            shared: true,
            ..Agent::named("cursor-sdk")
        };
        let args = [
            entry.to_string_lossy().into_owned(),
            "__cursor-sdk-worker".to_owned(),
        ];
        let launch = agent_scope::wrap(&agent, &node.to_string_lossy(), &args, &[]).await;
        let mut command = Command::new(&launch.command);
        command
            .args(&launch.args)
            .env("ELECTRON_RUN_AS_NODE", "1")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = GroupChild::spawn_in(&mut command, launch.unit)
            .map_err(|error| WorkerFailure::new("worker.spawn", error.to_string()))?;
        let registration = match child.pid().map(agent_scope::register).transpose() {
            Ok(registration) => registration.flatten(),
            Err(error) => {
                child.kill().await;
                return Err(WorkerFailure::new("worker.register", error.to_string()));
            }
        };
        let stdin = child.inner().stdin.take();
        let stdout = child.inner().stdout.take();
        let stderr = child.inner().stderr.take();
        let worker = Arc::new(Self {
            stdin: tokio::sync::Mutex::new(stdin),
            child: tokio::sync::Mutex::new(Some(child)),
            state: Mutex::new(State {
                pending: HashMap::new(),
                runs: HashMap::new(),
                shells: HashMap::new(),
                terminated: None,
                stderr: String::new(),
            }),
            next_id: AtomicU64::new(0),
            closing: AtomicBool::new(false),
            ended: watch::channel(false).0,
        });
        if let Some(mut stderr) = stderr {
            let reader = Arc::downgrade(&worker);
            tokio::spawn(async move {
                let mut chunk = [0u8; 4096];
                while let Ok(read) = stderr.read(&mut chunk).await {
                    if read == 0 {
                        break;
                    }
                    let Some(worker) = reader.upgrade() else {
                        break;
                    };
                    let mut state = lock(&worker.state);
                    state
                        .stderr
                        .push_str(&String::from_utf8_lossy(&chunk[..read]));
                    let excess = state.stderr.len().saturating_sub(MAX_STDERR_CHARS);
                    if excess > 0 {
                        let cut = (excess..state.stderr.len())
                            .find(|index| state.stderr.is_char_boundary(*index))
                            .unwrap_or(state.stderr.len());
                        state.stderr.drain(..cut);
                    }
                }
            });
        }
        if let Some(stdout) = stdout {
            let reader = worker.clone();
            tokio::spawn(async move {
                let mut lines = BufReader::new(stdout);
                let mut buffer = Vec::new();
                while let Some(line) = next_line(&mut lines, &mut buffer).await {
                    reader.handle_line(&line);
                }
                let code = {
                    let mut child = reader.child.lock().await;
                    match child.as_mut() {
                        Some(child) => {
                            tokio::time::timeout(Duration::from_millis(250), child.inner().wait())
                                .await
                                .ok()
                                .and_then(Result::ok)
                                .and_then(|status| status.code())
                        }
                        None => None,
                    }
                };
                // Drain the stderr tail before failing what is still waiting.
                tokio::time::sleep(Duration::from_millis(50)).await;
                reader.fail_all(code);
                drop(registration);
            });
        }
        Ok(worker)
    }

    fn handle_line(&self, line: &str) {
        if line.trim().is_empty() {
            return;
        }
        let Ok(message) = serde_json::from_str::<Value>(line) else {
            return;
        };
        let mut state = lock(&self.state);
        match message["type"].as_str() {
            Some("response") => {
                let Some(id) = message["id"].as_u64() else {
                    return;
                };
                if let Some((_, reply)) = state.pending.remove(&id) {
                    let result = if message["ok"] == true {
                        Ok(message["result"].clone())
                    } else {
                        Err(WorkerFailure {
                            method: message["error"]["method"]
                                .as_str()
                                .unwrap_or_default()
                                .to_owned(),
                            cause: message["error"]["cause"].clone(),
                        })
                    };
                    let _ = reply.send(result);
                }
            }
            Some("delta") => {
                if let Some(run) = message["sendId"]
                    .as_u64()
                    .and_then(|id| state.runs.get(&id))
                {
                    let _ = run.send(RunItem::Delta(message["update"].clone()));
                }
            }
            Some("startupPhase") => {
                if let (Some(run), Some(phase)) = (
                    message["sendId"]
                        .as_u64()
                        .and_then(|id| state.runs.get(&id)),
                    message["phase"].as_str(),
                ) {
                    let _ = run.send(RunItem::StartupPhase(phase.to_owned()));
                }
            }
            Some("runDone") => {
                if let Some(run) = message["sendId"]
                    .as_u64()
                    .and_then(|id| state.runs.remove(&id))
                {
                    let result = if message["ok"] == true {
                        Ok(message["result"].clone())
                    } else {
                        Err(WorkerFailure {
                            method: message["error"]["method"]
                                .as_str()
                                .unwrap_or_default()
                                .to_owned(),
                            cause: message["error"]["cause"].clone(),
                        })
                    };
                    let _ = run.send(RunItem::Done(result));
                }
            }
            Some("backgroundShell") => {
                if let Some(listener) = message["sessionId"]
                    .as_u64()
                    .and_then(|id| state.shells.get(&id))
                {
                    let _ = listener.send(message["event"].clone());
                }
            }
            _ => {}
        }
    }

    /// `failAllPending`: the worker is gone.
    fn fail_all(&self, code: Option<i32>) {
        let mut state = lock(&self.state);
        if state.terminated.is_none() {
            state.terminated = Some(code);
        }
        let stderr = state.stderr.clone();
        for (_, (method, reply)) in state.pending.drain() {
            let _ = reply.send(Err(exit_failure(&method, code, &stderr)));
        }
        for (_, run) in state.runs.drain() {
            let _ = run.send(RunItem::Done(Err(exit_failure("run.wait", code, &stderr))));
        }
        // Background shells live in the worker's process tree, so they end with it.
        state.shells.clear();
        drop(state);
        self.ended.send_replace(true);
    }

    pub fn next_id(&self) -> u64 {
        self.next_id.fetch_add(1, Ordering::SeqCst) + 1
    }

    pub fn is_alive(&self) -> bool {
        lock(&self.state).terminated.is_none() && !self.closing.load(Ordering::SeqCst)
    }

    pub fn ended(&self) -> watch::Receiver<bool> {
        self.ended.subscribe()
    }

    /// `requestWithId`: writes the frame and waits for its response.
    pub async fn request_with_id(
        &self,
        id: u64,
        frame: Value,
        method: &str,
    ) -> Result<Value, WorkerFailure> {
        let (reply, answer) = oneshot::channel();
        {
            let mut state = lock(&self.state);
            if let Some(code) = state.terminated {
                return Err(exit_failure(method, code, &state.stderr));
            }
            state.pending.insert(id, (method.to_owned(), reply));
        }
        let mut line = serde_json::to_string(&frame).unwrap_or_default();
        line.push('\n');
        let written = {
            let mut stdin = self.stdin.lock().await;
            match stdin.as_mut() {
                Some(stdin) => stdin.write_all(line.as_bytes()).await.is_ok(),
                None => false,
            }
        };
        if !written {
            let mut state = lock(&self.state);
            state.pending.remove(&id);
            let code = state.terminated.flatten();
            return Err(exit_failure(method, code, &state.stderr));
        }
        answer
            .await
            .unwrap_or_else(|_| Err(exit_failure(method, None, "")))
    }

    pub async fn request(&self, frame: Value, method: &str) -> Result<Value, WorkerFailure> {
        let id = self.next_id();
        let mut frame = frame;
        frame["id"] = json!(id);
        self.request_with_id(id, frame, method).await
    }

    pub fn register_run(&self, send_id: u64) -> mpsc::UnboundedReceiver<RunItem> {
        let (tx, rx) = mpsc::unbounded_channel();
        let mut state = lock(&self.state);
        if let Some(code) = state.terminated {
            let _ = tx.send(RunItem::Done(Err(exit_failure(
                "run.wait",
                code,
                &state.stderr,
            ))));
        } else {
            state.runs.insert(send_id, tx);
        }
        rx
    }

    pub fn unregister_run(&self, send_id: u64) {
        lock(&self.state).runs.remove(&send_id);
    }

    /// Fails the runs of a closed session (`failSessionRuns`) is done by the caller's own run
    /// loop; this only forwards the session's background shell events.
    pub fn listen_shells(&self, session_id: u64) -> mpsc::UnboundedReceiver<Value> {
        let (tx, rx) = mpsc::unbounded_channel();
        lock(&self.state).shells.insert(session_id, tx);
        rx
    }

    pub fn forget_shells(&self, session_id: u64) {
        lock(&self.state).shells.remove(&session_id);
    }

    /// `close(graceful)`: a `close` request and a short wait for the worker to exit, then the
    /// process group is killed.
    pub async fn close(&self, graceful: bool) {
        if self.closing.swap(true, Ordering::SeqCst) {
            return;
        }
        let alive = lock(&self.state).terminated.is_none();
        if graceful && alive {
            let _ = tokio::time::timeout(
                WORKER_CLOSE_TIMEOUT,
                self.request(json!({"type": "close"}), "agent.close"),
            )
            .await;
        }
        let mut child = self.child.lock().await;
        if let Some(mut child) = child.take() {
            if graceful && alive {
                let _ = tokio::time::timeout(WORKER_EXIT_TIMEOUT, child.inner().wait()).await;
            }
            child.kill().await;
        }
        self.stdin.lock().await.take();
        self.fail_all(None);
    }
}

/// The one worker every Cursor session shares, kept while any session uses it.
#[derive(Default)]
pub struct WorkerPool {
    shared: tokio::sync::Mutex<Option<(Arc<Worker>, usize)>>,
}

impl WorkerPool {
    pub async fn acquire(&self) -> Result<Arc<Worker>, WorkerFailure> {
        let mut shared = self.shared.lock().await;
        if let Some((worker, users)) = shared.as_mut()
            && worker.is_alive()
        {
            *users += 1;
            return Ok(worker.clone());
        }
        let worker = Worker::spawn().await?;
        *shared = Some((worker.clone(), 1));
        Ok(worker)
    }

    pub async fn release(&self, worker: &Arc<Worker>) {
        let close = {
            let mut shared = self.shared.lock().await;
            match shared.as_mut() {
                Some((current, users)) if Arc::ptr_eq(current, worker) => {
                    *users = users.saturating_sub(1);
                    if *users == 0 {
                        shared.take();
                        true
                    } else {
                        false
                    }
                }
                // A replaced worker (the old one died) closes once its last user leaves.
                _ => true,
            }
        };
        if close {
            worker.close(true).await;
        }
    }

    pub async fn shutdown(&self) {
        let worker = self.shared.lock().await.take();
        if let Some((worker, _)) = worker {
            worker.close(true).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn usage_limit_codes_match_the_sdk_pattern() {
        for code in [
            "resource_exhausted",
            "RATE_LIMITED",
            "rate_limited_changeable",
            "PRO_USER_USAGE_LIMIT",
            "free_rate_limit",
            "api_rate_limit_exceeded",
        ] {
            assert!(usage_limit_code(code), "{code}");
        }
        for code in [
            "unknown",
            "rate_limit_x",
            "usage_limit_reached",
            "pro-user_usage_limit",
        ] {
            assert!(!usage_limit_code(code), "{code}");
        }
    }

    #[test]
    fn failure_messages_name_codes_and_statuses() {
        let failure = WorkerFailure {
            method: "run.start".into(),
            cause: json!({"name": "ConnectError", "message": "denied", "code": "permission_denied", "status": 403}),
        };
        assert_eq!(
            failure.detailed_message(),
            "Cursor Agent SDK run.start failed: denied (permission_denied, HTTP 403)"
        );
    }
}
