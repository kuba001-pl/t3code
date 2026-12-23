//! Commands an ACP agent runs through T3 (`clientTerminals.ts`, `clientPolicy.ts`): Devin has no
//! shell of its own and asks its client for one.

use std::path::PathBuf;
use std::process::ExitStatus;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use rustix::process::Signal;
use serde_json::{Value, json};
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::process::Command;
use tokio::sync::{Notify, watch};

use super::child::GroupChild;
use super::lock;

const MAX_LIVE: usize = 16;
const MAX_UNRELEASED: usize = 64;
const MAX_RETAINED: usize = 32;
const MAX_RETAINED_BYTES: usize = 16 * 1024 * 1024;
const DEFAULT_LIMIT: usize = 4 * 1024 * 1024;
const MAX_LIMIT: usize = 8 * 1024 * 1024;
const DRAIN_GRACE: Duration = Duration::from_secs(1);
const KILL_GRACE: Duration = Duration::from_secs(5);

#[derive(Default)]
struct Output {
    bytes: Vec<u8>,
    limit: usize,
    truncated: bool,
}

impl Output {
    fn push(&mut self, text: &str) {
        self.bytes.extend_from_slice(text.as_bytes());
        self.trim(self.bytes.len().saturating_sub(self.limit));
    }

    /// Drops the oldest `excess` bytes, on a character boundary when read.
    fn trim(&mut self, excess: usize) {
        if excess > 0 {
            self.bytes.drain(..excess.min(self.bytes.len()));
            self.truncated = true;
        }
    }

    fn text(&self) -> String {
        let start = self
            .bytes
            .iter()
            .position(|byte| byte & 0b1100_0000 != 0b1000_0000)
            .unwrap_or(self.bytes.len());
        String::from_utf8_lossy(&self.bytes[start..]).into_owned()
    }
}

struct Terminal {
    id: String,
    session: String,
    output: Mutex<Output>,
    /// `TerminalExitStatus`, once the command ended and its output was read.
    exit: watch::Sender<Option<Value>>,
    released: watch::Sender<bool>,
    kill: Notify,
}

impl Terminal {
    fn released(&self) -> bool {
        *self.released.borrow()
    }

    async fn ended(&self) -> Value {
        let mut exit = self.exit.subscribe();
        match exit.wait_for(Option::is_some).await {
            Ok(status) => status.clone().unwrap_or_default(),
            Err(_) => Value::Null,
        }
    }

    async fn release(&self) {
        self.released.send_replace(true);
        self.ended().await;
    }
}

/// `AcpClientPolicyGrants`: ACP does not say which approved command a terminal belongs to, so an
/// approval covers the turn, or the session when the user chose that.
#[derive(Default)]
struct Grants {
    session: bool,
    turn: Option<String>,
}

pub struct ClientTerminals {
    cwd: PathBuf,
    /// The agent's own variables: its terminals act for the same thread.
    env: Vec<(String, String)>,
    list: Mutex<Vec<Arc<Terminal>>>,
    created: AtomicU64,
    grants: Mutex<Grants>,
    /// The thread's mode has the user approve commands.
    asks: AtomicBool,
}

impl ClientTerminals {
    pub fn new(cwd: PathBuf, env: Vec<(String, String)>) -> Self {
        Self {
            cwd,
            env,
            list: Mutex::default(),
            created: AtomicU64::new(1),
            grants: Mutex::default(),
            asks: AtomicBool::new(true),
        }
    }

    pub fn grant(&self, provider_turn_id: &str, for_session: bool) {
        let mut grants = lock(&self.grants);
        if for_session {
            grants.session = true;
        } else {
            grants.turn = Some(provider_turn_id.to_owned());
        }
    }

    /// The mode of the turn that starts; work it leaves behind keeps it (`latestRuntimePolicy`).
    pub fn set_asks(&self, asks: bool) {
        self.asks.store(asks, Ordering::Relaxed);
    }

    fn allows(&self, provider_turn_id: Option<&str>) -> bool {
        let grants = lock(&self.grants);
        !self.asks.load(Ordering::Relaxed)
            || grants.session
            || (provider_turn_id.is_some() && grants.turn.as_deref() == provider_turn_id)
    }

    /// Answers a `terminal/*` request; the error is the message the agent gets.
    pub async fn answer(
        &self,
        method: &str,
        params: &Value,
        provider_turn_id: Option<&str>,
    ) -> Result<Value, String> {
        if method == "terminal/create" {
            if !self.allows(provider_turn_id) {
                return Err("The active T3 runtime policy requires approval for terminal/create. Request permission with session/request_permission before retrying.".into());
            }
            return self.create(params);
        }
        let id = params["terminalId"].as_str().unwrap_or_default();
        let session = params["sessionId"].as_str().unwrap_or_default();
        let terminal = self
            .find(session, id)
            .filter(|terminal| !terminal.released())
            .ok_or_else(|| format!("ACP {method} received an unknown terminal ID '{id}'."))?;
        match method {
            "terminal/output" => {
                let output = lock(&terminal.output);
                let mut answer = json!({"output": output.text(), "truncated": output.truncated});
                if let Some(status) = terminal.exit.borrow().as_ref() {
                    answer["exitStatus"] = status.clone();
                }
                Ok(answer)
            }
            "terminal/wait_for_exit" => Ok(terminal.ended().await),
            "terminal/kill" => {
                terminal.kill.notify_one();
                terminal.ended().await;
                Ok(json!({}))
            }
            _ => {
                terminal.release().await;
                self.prune();
                Ok(json!({}))
            }
        }
    }

    fn find(&self, session: &str, id: &str) -> Option<Arc<Terminal>> {
        lock(&self.list)
            .iter()
            .find(|terminal| terminal.id == id && terminal.session == session)
            .cloned()
    }

    fn create(&self, params: &Value) -> Result<Value, String> {
        let mut list = lock(&self.list);
        let unreleased = list.iter().filter(|terminal| !terminal.released());
        let live = unreleased
            .clone()
            .filter(|terminal| terminal.exit.borrow().is_none())
            .count();
        if unreleased.count() >= MAX_UNRELEASED {
            return Err(format!(
                "ACP terminal/create exceeded the limit of {MAX_UNRELEASED} unreleased terminals."
            ));
        }
        if live >= MAX_LIVE {
            return Err(format!(
                "ACP terminal/create exceeded the limit of {MAX_LIVE} concurrent terminals."
            ));
        }
        let line = params["command"].as_str().unwrap_or_default();
        let args: Vec<&str> = params["args"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .collect();
        // Devin sends shell source rather than a program and its arguments.
        let mut command = if args.is_empty() {
            let mut shell = Command::new("/bin/sh");
            shell.args(["-c", line]);
            shell
        } else {
            let mut program = Command::new(line);
            program.args(args);
            program
        };
        command
            .current_dir(
                params["cwd"]
                    .as_str()
                    .map_or(self.cwd.clone(), PathBuf::from),
            )
            .env_remove("T3CODE_THREAD_ID")
            .envs(self.env.iter().map(|(name, value)| (name, value)))
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());
        for variable in params["env"].as_array().into_iter().flatten() {
            if let (Some(name), Some(value)) =
                (variable["name"].as_str(), variable["value"].as_str())
            {
                command.env(name, value);
            }
        }
        let child = GroupChild::spawn(&mut command)
            .map_err(|_| format!("Could not start terminal command '{line}'."))?;
        let number = self.created.fetch_add(1, Ordering::Relaxed);
        let limit = params["outputByteLimit"]
            .as_u64()
            .map_or(DEFAULT_LIMIT, |limit| {
                usize::try_from(limit).unwrap_or(MAX_LIMIT)
            });
        let terminal = Arc::new(Terminal {
            id: format!("t3-term-{number}"),
            session: params["sessionId"].as_str().unwrap_or_default().to_owned(),
            output: Mutex::new(Output {
                limit: limit.min(MAX_LIMIT),
                ..Output::default()
            }),
            exit: watch::Sender::new(None),
            released: watch::Sender::new(false),
            kill: Notify::new(),
        });
        list.push(terminal.clone());
        let answer = json!({"terminalId": terminal.id});
        tokio::spawn(run(child, terminal));
        Ok(answer)
    }

    /// Released terminals keep their output for the tool calls that show it, within limits.
    fn prune(&self) {
        let mut list = lock(&self.list);
        let size = |terminal: &Arc<Terminal>| lock(&terminal.output).bytes.len();
        let mut count = list.iter().filter(|terminal| terminal.released()).count();
        let mut bytes: usize = list.iter().filter(|t| t.released()).map(size).sum();
        list.retain(|terminal| {
            if !terminal.released() || (count <= MAX_RETAINED && bytes <= MAX_RETAINED_BYTES) {
                return true;
            }
            count -= 1;
            bytes -= size(terminal);
            false
        });
    }

    /// `resolveEmbeddedTerminalContent`: a tool call that shows a terminal gets its output.
    pub fn fill(&self, params: &mut Value) {
        let session = params["sessionId"].as_str().unwrap_or_default().to_owned();
        let update = &mut params["update"];
        if !matches!(
            update["sessionUpdate"].as_str(),
            Some("tool_call" | "tool_call_update")
        ) {
            return;
        }
        let Some(content) = update.get_mut("content").and_then(Value::as_array_mut) else {
            return;
        };
        for entry in content
            .iter_mut()
            .filter(|entry| entry["type"] == "terminal")
        {
            let id = entry["terminalId"].as_str().unwrap_or_default();
            let text = self.find(&session, id).map_or_else(
                || format!("[terminal {id}]"),
                |terminal| lock(&terminal.output).text(),
            );
            *entry = json!({"type": "content", "content": {"type": "text", "text": text}});
        }
    }

    pub async fn dispose_all(&self) {
        let list = lock(&self.list).clone();
        for terminal in &list {
            terminal.released.send_replace(true);
        }
        for terminal in &list {
            terminal.ended().await;
        }
    }
}

/// Runs one terminal's command until it is released: jobs it left in the background live on
/// after it ended, as they do in Node.
async fn run(mut child: GroupChild, terminal: Arc<Terminal>) {
    let pipes = (child.inner().stdout.take(), child.inner().stderr.take());
    let reading = {
        let terminal = terminal.clone();
        tokio::spawn(async move {
            tokio::join!(read(pipes.0, &terminal), read(pipes.1, &terminal));
        })
    };
    let mut released = terminal.released.subscribe();
    let release = async {
        let _ = released.wait_for(|released| *released).await;
    };
    let status = tokio::select! {
        status = child.inner().wait() => status,
        () = terminal.kill.notified() => {
            child.stop(true, KILL_GRACE).await;
            child.inner().wait().await
        }
        () = release => {
            child.stop(true, KILL_GRACE).await;
            child.inner().wait().await
        }
    };
    if status
        .as_ref()
        .is_ok_and(|status| status.code().is_some_and(|code| code != 0))
    {
        child.signal(Signal::TERM);
    }
    // A background job can hold the pipes open for as long as it runs.
    let _ = tokio::time::timeout(DRAIN_GRACE, reading).await;
    terminal.exit.send_replace(Some(exit_status(status.ok())));
    let _ = released.wait_for(|released| *released).await;
    child.stop(true, KILL_GRACE).await;
}

fn exit_status(status: Option<ExitStatus>) -> Value {
    use std::os::unix::process::ExitStatusExt;
    let signal = status
        .and_then(|status| status.signal())
        .and_then(super::acp::signal_name);
    json!({"exitCode": status.and_then(|status| status.code()), "signal": signal})
}

async fn read(pipe: Option<impl AsyncRead + Unpin>, terminal: &Terminal) {
    let Some(mut pipe) = pipe else { return };
    let mut pending: Vec<u8> = Vec::new();
    let mut chunk = vec![0; 16 * 1024];
    loop {
        let read = pipe.read(&mut chunk).await.unwrap_or(0);
        pending.extend_from_slice(&chunk[..read]);
        // A character split between two reads waits for its other half.
        let whole = match std::str::from_utf8(&pending) {
            Err(error) if read > 0 && error.error_len().is_none() => error.valid_up_to(),
            _ => pending.len(),
        };
        let text = String::from_utf8_lossy(&pending[..whole]).into_owned();
        pending.drain(..whole);
        lock(&terminal.output).push(&text);
        if read == 0 {
            return;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_terminal_keeps_its_newest_output_and_reports_how_it_ended() {
        let terminals = ClientTerminals::new(std::env::temp_dir(), Vec::new());
        let ask = async |method: &str, params: &Value| terminals.answer(method, params, None).await;
        let command =
            json!({"sessionId": "s", "command": "printf 'aéé'; exit 3", "outputByteLimit": 3});
        assert!(ask("terminal/create", &command).await.is_err());
        terminals.set_asks(false);
        let created = ask("terminal/create", &command).await.unwrap();
        let named = json!({"sessionId": "s", "terminalId": created["terminalId"]});
        let status = json!({"exitCode": 3, "signal": null});
        assert_eq!(
            ask("terminal/wait_for_exit", &named).await,
            Ok(status.clone())
        );
        assert_eq!(
            ask("terminal/output", &named).await,
            Ok(json!({"output": "é", "truncated": true, "exitStatus": status}))
        );
        let sleeper = json!({"sessionId": "s", "command": "sleep 60"});
        let created = ask("terminal/create", &sleeper).await.unwrap();
        let named = json!({"sessionId": "s", "terminalId": created["terminalId"]});
        ask("terminal/kill", &named).await.unwrap();
        assert_eq!(
            ask("terminal/wait_for_exit", &named).await,
            Ok(json!({"exitCode": null, "signal": "SIGTERM"}))
        );
        ask("terminal/release", &named).await.unwrap();
        assert!(ask("terminal/output", &named).await.is_err());
    }
}
