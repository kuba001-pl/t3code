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
use super::claude_process::{self, Tree};
use crate::agent_scope::{self, Agent};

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
    /// The last of what the CLI wrote to stderr, to say why it exited.
    stderr_tail: Arc<std::sync::Mutex<String>>,
    /// Adds a frame to what the reader reads; gone once the CLI's stdout ends.
    pub frames: mpsc::WeakUnboundedSender<Value>,
    /// Ends the frames; what the CLI still sends while it exits is not read.
    closed: tokio::sync::watch::Sender<bool>,
    /// What the CLI started, where no scope of its own holds it.
    tree: Option<Arc<Tree>>,
}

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

const STDERR_TAIL: usize = 2_048;
/// Claude Code's refusal of bypassPermissions as root, which it explains only on stderr.
const ROOT_REFUSAL: &str =
    "--dangerously-skip-permissions cannot be used with root/sudo privileges for security reasons";
pub(super) const CONVERSATION_NOT_FOUND: &str = "Claude Code could not find this conversation to resume. Send the message again to continue in a new Claude session with this thread's history.";

fn signal_name(signal: i32) -> &'static str {
    match signal {
        1 => "SIGHUP",
        2 => "SIGINT",
        3 => "SIGQUIT",
        4 => "SIGILL",
        5 => "SIGTRAP",
        6 => "SIGABRT",
        7 => "SIGBUS",
        8 => "SIGFPE",
        9 => "SIGKILL",
        10 => "SIGUSR1",
        11 => "SIGSEGV",
        12 => "SIGUSR2",
        13 => "SIGPIPE",
        14 => "SIGALRM",
        15 => "SIGTERM",
        _ => "unknown",
    }
}

/// Script entries run through node, which a scope cannot be put in front of.
const SCRIPT_EXTENSIONS: [&str; 5] = [".js", ".mjs", ".tsx", ".ts", ".jsx"];

fn prepare(command: &mut Command, env: &[(String, String)]) {
    // `mergeClaudeProcessEnvironment`: a claude spawned with a launching Claude Code session's
    // variables would act as part of that session.
    for name in super::claude::HOST_SESSION_VARIABLES {
        command.env_remove(name);
    }
    command
        .env_remove("ELECTRON_RUN_AS_NODE")
        .env_remove("FORCE_CODE_TERMINAL")
        .envs(env.iter().map(|(k, v)| (k.as_str(), v.as_str())))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
}

impl StreamJsonClient {
    /// A short-lived helper, in the server's own scope.
    pub fn spawn(
        binary: &str,
        args: &[String],
        cwd: &Path,
        env: &[(String, String)],
    ) -> Result<(Arc<Self>, Inbound), StreamError> {
        let mut command = Command::new(binary);
        command.args(args).current_dir(cwd);
        prepare(&mut command, env);
        let child = GroupChild::spawn(&mut command).map_err(StreamError::Spawn)?;
        Self::read(child, None)
    }

    /// A working agent, for `thread_id` when it is the thread's own.
    pub async fn open(
        binary: &str,
        args: &[String],
        cwd: &Path,
        env: &[(String, String)],
        thread_id: Option<&str>,
    ) -> Result<(Arc<Self>, Inbound), StreamError> {
        let is_script = SCRIPT_EXTENSIONS.iter().any(|end| binary.ends_with(end));
        let launch = if is_script {
            agent_scope::as_it_is(binary, args)
        } else {
            let agent = Agent {
                thread_id,
                ..Agent::named("claude")
            };
            agent_scope::wrap(&agent, binary, args, env).await
        };
        let started = claude_process::spawn(
            &launch.command,
            &launch.args,
            cwd,
            launch.unit,
            |command| prepare(command, env),
        );
        let (child, tree) = started.await.map_err(StreamError::Spawn)?;
        Self::read(child, tree)
    }

    fn read(
        mut child: GroupChild,
        tree: Option<Arc<Tree>>,
    ) -> Result<(Arc<Self>, Inbound), StreamError> {
        let stdin = child.inner().stdin.take().ok_or(StreamError::Closed)?;
        let stdout = child.inner().stdout.take().ok_or(StreamError::Closed)?;
        let stderr_tail: Arc<std::sync::Mutex<String>> = Arc::default();
        if let Some(stderr) = child.inner().stderr.take() {
            let tail = stderr_tail.clone();
            tokio::spawn(async move {
                let mut reader = BufReader::new(stderr);
                let mut buffer = Vec::new();
                while let Some(line) = next_line(&mut reader, &mut buffer).await {
                    eprintln!("claude: {line}");
                    let mut tail = tail
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    tail.push_str(&line);
                    tail.push('\n');
                    let mut cut = tail.len().saturating_sub(STDERR_TAIL);
                    while !tail.is_char_boundary(cut) {
                        cut += 1;
                    }
                    tail.drain(..cut);
                }
            });
        }
        let waiters: Waiters = Arc::default();
        let (tx, rx) = mpsc::unbounded_channel();
        let frames = tx.downgrade();
        let reader_waiters = waiters.clone();
        let reader_tree = tree.clone();
        let (closed, mut closing) = tokio::sync::watch::channel(false);
        tokio::spawn(async move {
            let mut reader = BufReader::new(stdout);
            let mut buffer = Vec::new();
            loop {
                let line = tokio::select! {
                    biased;
                    Ok(_) = closing.wait_for(|closed| *closed) => break,
                    line = next_line(&mut reader, &mut buffer) => line,
                };
                let Some(line) = line else {
                    break;
                };
                let Ok(message) = serde_json::from_str::<Value>(&line) else {
                    continue;
                };
                // The result waits for the turn's last look at what the CLI started, so a session
                // closed on it still ends that job.
                match (&reader_tree, message["type"].as_str()) {
                    (Some(tree), Some("result")) => tree.settle().await,
                    (Some(tree), Some("assistant")) => tree.work(),
                    _ => {}
                }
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
            drop(tx);
            reader_waiters
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clear();
            let _ = tokio::io::copy(&mut reader, &mut tokio::io::sink()).await;
        });
        Ok((
            Arc::new(Self {
                stdin: Mutex::new(Some(stdin)),
                child: Mutex::new(child),
                waiters,
                stderr_tail,
                frames,
                closed,
                tree,
            }),
            rx,
        ))
    }

    pub async fn send(&self, message: &Value) -> Result<(), StreamError> {
        if let Some(tree) = self.tree.as_ref().filter(|_| message["type"] == "user") {
            tree.work();
        }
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

    /// Ends input and lets the CLI exit on its own; the SDK sends SIGTERM after two seconds and
    /// SIGKILL five later. Its process group goes with it (`spawnClaudeProcessGroup`).
    pub async fn close(&self) {
        // A job started since the last look is recorded before the CLI is told to exit.
        if let Some(tree) = &self.tree {
            tree.refresh().await;
        }
        self.closed.send_replace(true);
        self.stdin.lock().await.take();
        let mut child = self.child.lock().await;
        let exited = tokio::time::timeout(Duration::from_secs(2), child.inner().wait()).await;
        child.stop(exited.is_err(), Duration::from_secs(5)).await;
    }

    /// Why a stream that ended on its own ended (`finalizeActiveTurnAfterQueryExit`).
    /// `answered`: Claude sent the session anything at all.
    pub async fn exit_failure(&self, answered: bool) -> Value {
        use std::os::unix::process::ExitStatusExt;
        let exited = tokio::time::timeout(Duration::from_secs(5), async {
            self.child.lock().await.inner().wait().await
        })
        .await;
        let exit = match exited {
            Ok(Ok(status)) => match (status.code(), status.signal()) {
                (Some(0), _) => None,
                (Some(code), _) => Some((
                    format!("Claude Code process exited with code {code}"),
                    "process_exited_nonzero",
                )),
                (None, Some(signal)) => Some((
                    format!(
                        "Claude Code process terminated by signal {}",
                        signal_name(signal)
                    ),
                    "process_killed_by_signal",
                )),
                (None, None) => None,
            },
            _ => None,
        };
        let tail = self
            .stderr_tail
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let failure = |message: Option<&str>, code: Option<&str>| {
            super::failure::Failure {
                class: Some("transport_error"),
                message,
                code,
                ..Default::default()
            }
            .build()
        };
        if !answered && tail.contains(ROOT_REFUSAL) {
            let message = format!("Claude Code exited before it started: {ROOT_REFUSAL}");
            return failure(Some(&message), None);
        }
        if !answered && tail.contains("No conversation found with session ID:") {
            return failure(Some(CONVERSATION_NOT_FOUND), None);
        }
        match exit {
            Some((status, _)) if !answered => {
                let guidance =
                    super::failure::exit_guidance(super::failure::permission_denied(&tail));
                failure(
                    Some(&format!("{status} before it started. {guidance}")),
                    None,
                )
            }
            Some((status, code)) => failure(Some(&format!("{status}.")), Some(code)),
            None => failure(None, None),
        }
    }

    pub async fn kill(&self) {
        self.child.lock().await.kill().await;
    }
}
