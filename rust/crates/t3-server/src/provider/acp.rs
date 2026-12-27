//! A JSON-RPC 2.0 client for an ACP agent over stdio: one JSON message per line
//! (`packages/effect-acp`). The agent also sends requests (permission, elicitation), which
//! arrive with notifications on one ordered channel and are answered with [`AcpClient::respond`].

use super::acp_flavor::ConfigState;
use super::acp_v2::Generation;
use std::collections::HashMap;
use std::path::Path;
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};

use serde_json::{Value, json};
use tokio::io::{AsyncWriteExt, BufReader};
use tokio::process::{ChildStdin, Command};
use tokio::sync::{Mutex, mpsc, oneshot};

use super::child::{GroupChild, next_line};
use crate::agent_scope::{self, Agent};

#[derive(Debug, thiserror::Error)]
pub enum AcpError {
    #[error("failed to start the agent: {0}")]
    Spawn(std::io::Error),
    #[error("the agent exited")]
    Closed,
    /// Antigravity asked for a Google sign-in outside its sign-in flow.
    #[error("Sign in to Antigravity in Settings before you continue.")]
    SignInRequired,
    #[error("agent error {code}: {message}")]
    Rpc {
        code: i64,
        message: String,
        /// The error's `data`, `Null` when it has none.
        data: Value,
    },
}

/// A message the agent sent on its own initiative.
#[derive(Debug)]
pub enum Inbound {
    Notification {
        method: String,
        params: Value,
    },
    Request {
        id: Value,
        method: String,
        params: Value,
    },
    /// The answer to a [`AcpClient::request_in_order`] request, after everything sent before it.
    Response {
        id: i64,
        result: Result<Value, AcpError>,
    },
    /// The agent's output ended.
    Exited,
    /// Everything read before it was handled ([`AcpClient::caught_up`]).
    CaughtUp(oneshot::Sender<()>),
}

enum Waiter {
    Reply {
        reply: oneshot::Sender<Result<Value, AcpError>>,
        /// The answer opens a session, so it carries the whole configuration.
        opens: bool,
    },
    InOrder,
}

type Pending = Arc<std::sync::Mutex<HashMap<i64, Waiter>>>;

/// What [`Watch`] makes of a line the agent printed.
pub enum Seen {
    Pass,
    /// It was for the watcher, not for the protocol or the log.
    Taken,
    /// The agent wants a sign-in nobody is there to give: it is stopped, and every request fails
    /// with [`AcpError::SignInRequired`].
    SignIn,
}

/// Sees every line before anything else does; the flag tells stderr from stdout.
pub type Watch = Arc<dyn Fn(&str, bool) -> Seen + Send + Sync>;

/// How to start an agent process.
pub struct Spawn<'a> {
    pub command: &'a str,
    pub args: &'a [String],
    pub cwd: &'a Path,
    /// Variables set on top of the server's environment.
    pub env: Vec<(String, String)>,
    /// Variables removed from the inherited environment.
    pub env_remove: Vec<&'static str>,
    /// `extendEnv: false`: the agent has `env` alone.
    pub clean_env: bool,
    pub watch: Option<Watch>,
    /// Codex's app-server speaks JSON-RPC without the `"jsonrpc"` member.
    pub jsonrpc_member: bool,
    /// Prefix for the agent's stderr lines in the server log.
    pub log_label: &'static str,
    /// The scope it runs in; a helper without one runs in the server's.
    pub agent: Option<Agent<'a>>,
}

pub struct AcpClient {
    stdin: Mutex<Option<ChildStdin>>,
    jsonrpc_member: bool,
    next_id: AtomicI64,
    /// Numbers for [`Self::request_extension`], which T3's agents see counted from 1.
    next_extension_id: AtomicI64,
    pending: Pending,
    /// What the agent's protocol generation needs translated.
    generation: Arc<std::sync::Mutex<Generation>>,
    child: Arc<Mutex<GroupChild>>,
    /// The session's options as the agent last reported them. Written while reading its output:
    /// an update sent right behind an answer must not lose to that answer.
    pub config: Arc<std::sync::Mutex<ConfigState>>,
    /// How the process ended, once its output closed (`processExitStatus`).
    exit: Arc<std::sync::Mutex<Option<String>>>,
    /// The agent printed that the system refused it a file or folder.
    refused_access: Arc<AtomicBool>,
    wants_sign_in: Arc<AtomicBool>,
    inbound: mpsc::WeakUnboundedSender<Inbound>,
}

impl AcpClient {
    /// Starts the agent; inbound traffic arrives on the returned channel until it exits.
    pub async fn spawn_with(
        spec: &Spawn<'_>,
    ) -> Result<(Arc<Self>, mpsc::UnboundedReceiver<Inbound>), AcpError> {
        let launch = match &spec.agent {
            Some(agent) => agent_scope::wrap(agent, spec.command, spec.args, &spec.env).await,
            None => agent_scope::as_it_is(spec.command, spec.args),
        };
        let mut command = Command::new(&launch.command);
        command.args(&launch.args).current_dir(spec.cwd);
        if spec.clean_env {
            command.env_clear();
        }
        for name in &spec.env_remove {
            command.env_remove(name);
        }
        command.envs(spec.env.iter().map(|(k, v)| (k.as_str(), v.as_str())));
        let label = spec.log_label;
        command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = GroupChild::spawn_in(&mut command, launch.unit).map_err(AcpError::Spawn)?;
        let stdin = child.inner().stdin.take().ok_or(AcpError::Closed)?;
        let stdout = child.inner().stdout.take().ok_or(AcpError::Closed)?;
        let refused_access = Arc::new(AtomicBool::new(false));
        let wants_sign_in = Arc::new(AtomicBool::new(false));
        let stderr = child.inner().stderr.take();
        let child = Arc::new(Mutex::new(child));
        let pending: Pending = Arc::default();
        let refuse_sign_in = {
            let (child, pending) = (child.clone(), pending.clone());
            let wants_sign_in = wants_sign_in.clone();
            async move || {
                wants_sign_in.store(true, Ordering::Relaxed);
                super::lock(&pending).clear();
                child.lock().await.kill().await;
            }
        };
        if let Some(stderr) = stderr {
            let refused_access = refused_access.clone();
            let (watch, refuse_sign_in) = (spec.watch.clone(), refuse_sign_in.clone());
            tokio::spawn(async move {
                let mut reader = BufReader::new(stderr);
                let mut buffer = Vec::new();
                while let Some(line) = next_line(&mut reader, &mut buffer).await {
                    match watch
                        .as_ref()
                        .map_or(Seen::Pass, |watch| watch(&line, true))
                    {
                        Seen::Pass => {}
                        Seen::Taken => continue,
                        Seen::SignIn => {
                            refuse_sign_in().await;
                            break;
                        }
                    }
                    if super::failure::permission_denied(&line) {
                        refused_access.store(true, Ordering::Relaxed);
                    }
                    eprintln!("{label}: {line}");
                }
            });
        }
        let (tx, rx) = mpsc::unbounded_channel();
        let inbound = tx.downgrade();
        let reader_pending = pending.clone();
        let watch = spec.watch.clone();
        let exit: Arc<std::sync::Mutex<Option<String>>> = Arc::default();
        let (reader_child, reader_exit) = (child.clone(), exit.clone());
        let config: Arc<std::sync::Mutex<ConfigState>> = Arc::default();
        let reader_config = config.clone();
        let generation: Arc<std::sync::Mutex<Generation>> = Arc::default();
        let reader_generation = generation.clone();
        tokio::spawn(async move {
            let mut reader = BufReader::new(stdout);
            let mut buffer = Vec::new();
            let settle = |id: i64, result: Result<Value, AcpError>| {
                let waiter = reader_pending
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .remove(&id);
                match waiter {
                    Some(Waiter::Reply { reply, opens }) => {
                        if let Ok(answer) = &result {
                            super::lock(&reader_config).on_answer(answer, opens);
                        }
                        let _ = reply.send(result);
                    }
                    Some(Waiter::InOrder) => {
                        let _ = tx.send(Inbound::Response { id, result });
                    }
                    None => {}
                }
            };
            while let Some(line) = next_line(&mut reader, &mut buffer).await {
                match watch
                    .as_ref()
                    .map_or(Seen::Pass, |watch| watch(&line, false))
                {
                    Seen::Pass => {}
                    Seen::Taken => continue,
                    Seen::SignIn => {
                        refuse_sign_in().await;
                        break;
                    }
                }
                let Ok(mut message) = serde_json::from_str::<Value>(&line) else {
                    continue;
                };
                let method = message["method"].as_str().map(str::to_owned);
                let ended = method.as_deref().and_then(|method| {
                    super::lock(&reader_generation).incoming(method, &mut message)
                });
                let method = method.as_deref();
                match (method, message.get("id")) {
                    (Some(method), Some(id)) if !id.is_null() => {
                        let _ = tx.send(Inbound::Request {
                            id: id.clone(),
                            method: method.to_owned(),
                            params: message.get("params").cloned().unwrap_or(Value::Null),
                        });
                    }
                    (Some(method), _) => {
                        if method == "session/update" {
                            super::lock(&reader_config).on_update(&message["params"]["update"]);
                        }
                        let _ = tx.send(Inbound::Notification {
                            method: method.to_owned(),
                            params: message.get("params").cloned().unwrap_or(Value::Null),
                        });
                        if let Some((prompt, end)) = ended {
                            settle(prompt, Ok(end));
                        }
                    }
                    (None, Some(id)) => {
                        let Some(id) = id.as_i64() else { continue };
                        let result = match message.get("error") {
                            Some(error) => Err(AcpError::Rpc {
                                code: error.get("code").and_then(Value::as_i64).unwrap_or(0),
                                message: error
                                    .get("message")
                                    .and_then(Value::as_str)
                                    .unwrap_or_default()
                                    .to_owned(),
                                data: error.get("data").cloned().unwrap_or(Value::Null),
                            }),
                            None => Ok(message.get("result").cloned().unwrap_or(Value::Null)),
                        };
                        let answer = super::lock(&reader_generation).answer(id, result);
                        if let Some(result) = answer {
                            settle(id, result);
                        }
                    }
                    (None, None) => {}
                }
            }
            // The agent is gone: fail every request still waiting for it.
            reader_pending
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clear();
            let status = exit_status(&reader_child).await;
            *reader_exit
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(status);
            let _ = tx.send(Inbound::Exited);
        });
        Ok((
            Arc::new(Self {
                stdin: Mutex::new(Some(stdin)),
                jsonrpc_member: spec.jsonrpc_member,
                // effect's RPC client numbers ACP requests from 2^30, as T3's agents see them.
                next_id: AtomicI64::new(if spec.jsonrpc_member { 1 << 30 } else { 1 }),
                next_extension_id: AtomicI64::new(1),
                pending,
                generation,
                child,
                config,
                exit,
                refused_access,
                wants_sign_in,
                inbound,
            }),
            rx,
        ))
    }

    /// `processExitStatus` of the exited agent: ` after signal SIGKILL`, ` with code 1`, or empty
    /// when its status is unknown (or it has not exited).
    pub fn exit_status(&self) -> String {
        self.exit
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
            .unwrap_or_default()
    }

    /// The exit of an agent that closed its connection, as T3 tells it: `provider process exited
    /// with code 1. <what to do>`.
    pub async fn exit_reason(&self) -> String {
        // The reader fails the waiting requests before it has the status.
        for _ in 0..200 {
            if self.exited() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        format!(
            "provider process exited{}. {}",
            self.exit_status(),
            super::failure::exit_guidance(self.refused_access.load(Ordering::Relaxed))
        )
    }

    /// Whether the agent process has exited.
    pub fn exited(&self) -> bool {
        self.exit
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_some()
    }

    /// Numbers the next request `first` (the Muse SDK counts from 1).
    pub fn number_requests_from(&self, first: i64) {
        self.next_id.store(first, Ordering::Relaxed);
    }

    async fn write(&self, mut message: Value) -> Result<(), AcpError> {
        if !self.jsonrpc_member
            && let Value::Object(object) = &mut message
        {
            object.shift_remove("jsonrpc");
        }
        let mut line = message.to_string();
        line.push('\n');
        let mut guard = self.stdin.lock().await;
        let stdin = guard.as_mut().ok_or(AcpError::Closed)?;
        stdin
            .write_all(line.as_bytes())
            .await
            .map_err(|_| self.closed())?;
        stdin.flush().await.map_err(|_| self.closed())
    }

    pub async fn request(&self, method: &str, params: Value) -> Result<Value, AcpError> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        self.request_with_id(id, method, params).await
    }

    /// The runtime's own `request`, for methods outside the ACP schema.
    pub async fn request_extension(&self, method: &str, params: Value) -> Result<Value, AcpError> {
        let id = self.next_extension_id.fetch_add(1, Ordering::Relaxed);
        self.request_with_id(id, method, params).await
    }

    async fn request_with_id(
        &self,
        id: i64,
        method: &str,
        params: Value,
    ) -> Result<Value, AcpError> {
        let opens = matches!(method, "session/new" | "session/fork");
        let (method, params) = super::lock(&self.generation).request(id, method, params)?;
        let (tx, rx) = oneshot::channel();
        self.pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(id, Waiter::Reply { reply: tx, opens });
        self.write(self.request_frame(id, &method, params)).await?;
        rx.await.map_err(|_| self.closed())?
    }

    fn closed(&self) -> AcpError {
        if self.wants_sign_in.load(Ordering::Relaxed) {
            AcpError::SignInRequired
        } else {
            AcpError::Closed
        }
    }

    /// Returns once every message read so far went through the inbound channel's consumer.
    pub async fn caught_up(&self) {
        let (reached, wait) = oneshot::channel();
        if let Some(tx) = self.inbound.upgrade()
            && tx.send(Inbound::CaughtUp(reached)).is_ok()
        {
            let _ = wait.await;
        }
    }

    /// Sends a request whose answer arrives as [`Inbound::Response`] on the inbound channel,
    /// ordered after every notification the agent sent before answering.
    pub async fn request_in_order(&self, method: &str, params: Value) -> Result<i64, AcpError> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (method, params) = super::lock(&self.generation).request(id, method, params)?;
        self.pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(id, Waiter::InOrder);
        self.write(self.request_frame(id, &method, params)).await?;
        Ok(id)
    }

    /// Codex's client sends a request without params as one with no `params` member; the usage
    /// read alone has them, as `null`.
    fn request_frame(&self, id: i64, method: &str, params: Value) -> Value {
        if params.is_null() && !self.jsonrpc_member && method != "account/rateLimits/read" {
            json!({"id": id, "method": method})
        } else {
            json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params})
        }
    }

    pub async fn notify(&self, method: &str, params: Value) -> Result<(), AcpError> {
        let message = if params.is_null() {
            json!({"jsonrpc": "2.0", "method": method})
        } else {
            json!({"jsonrpc": "2.0", "method": method, "params": params})
        };
        self.write(message).await
    }

    /// Answers an agent request with a JSON-RPC error.
    pub async fn respond_error(&self, id: Value, code: i64, message: &str) -> Result<(), AcpError> {
        self.write(json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message}}))
            .await
    }

    pub async fn respond(&self, id: Value, result: Value) -> Result<(), AcpError> {
        self.write(json!({"jsonrpc": "2.0", "id": id, "result": result}))
            .await
    }

    /// `None` once the agent was reaped.
    pub async fn process_id(&self) -> Option<u32> {
        self.child.lock().await.inner().id()
    }

    /// Kills the agent and everything it started.
    pub async fn kill(&self) {
        self.child.lock().await.kill().await;
    }

    /// Closes the agent's input and terminates its process group, killing what is left after
    /// `grace` (Codex's `forceKillAfter`).
    pub async fn shutdown(&self, grace: std::time::Duration) {
        self.stdin.lock().await.take();
        self.child.lock().await.stop(true, grace).await;
    }
}

/// The exit of an agent whose output closed, waited for briefly (it may close its output and
/// linger).
async fn exit_status(child: &Mutex<GroupChild>) -> String {
    use std::os::unix::process::ExitStatusExt;
    for _ in 0..200 {
        let status = child.lock().await.inner().try_wait();
        match status {
            Ok(Some(status)) => {
                if let Some(name) = status.signal().and_then(signal_name) {
                    return format!(" after signal {name}");
                }
                return status
                    .code()
                    .map(|code| format!(" with code {code}"))
                    .unwrap_or_default();
            }
            Ok(None) => tokio::time::sleep(std::time::Duration::from_millis(10)).await,
            Err(_) => break,
        }
    }
    String::new()
}

pub(super) fn signal_name(raw: i32) -> Option<&'static str> {
    use rustix::process::Signal;
    [
        (Signal::HUP, "SIGHUP"),
        (Signal::INT, "SIGINT"),
        (Signal::QUIT, "SIGQUIT"),
        (Signal::ILL, "SIGILL"),
        (Signal::TRAP, "SIGTRAP"),
        (Signal::ABORT, "SIGABRT"),
        (Signal::BUS, "SIGBUS"),
        (Signal::FPE, "SIGFPE"),
        (Signal::KILL, "SIGKILL"),
        (Signal::USR1, "SIGUSR1"),
        (Signal::SEGV, "SIGSEGV"),
        (Signal::USR2, "SIGUSR2"),
        (Signal::PIPE, "SIGPIPE"),
        (Signal::ALARM, "SIGALRM"),
        (Signal::TERM, "SIGTERM"),
    ]
    .into_iter()
    .find(|(signal, _)| signal.as_raw() == raw)
    .map(|(_, name)| name)
}
