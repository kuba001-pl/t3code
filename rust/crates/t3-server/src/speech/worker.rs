//! Child processes that run the speech libraries, so that a crash, a hang or a cancelled run
//! costs one process and never the server. Each answers one request at a time.
//!
//! A message is the length of its JSON, the length of its bytes (both little-endian `u32`), the
//! JSON and the bytes.

use std::ffi::OsString;
use std::io;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::Value;
use tokio::io::{AsyncRead, AsyncReadExt as _, AsyncWriteExt as _};
use tokio::process::{Child, Command};
use tokio::sync::{mpsc, oneshot, watch};

/// The hidden command of `t3` that becomes such a process.
pub(crate) const COMMAND: &str = "__speech-worker";

const STDERR_TAIL: usize = 2000;

#[derive(Debug, Default)]
pub(crate) struct Message {
    pub header: Value,
    pub data: Vec<u8>,
}

impl Message {
    pub fn new(header: Value) -> Self {
        Self {
            header,
            data: Vec::new(),
        }
    }

    pub fn encode(&self) -> io::Result<Vec<u8>> {
        let header = serde_json::to_vec(&self.header)?;
        let length = |bytes: &[u8]| u32::try_from(bytes.len()).map_err(io::Error::other);
        let mut frame = Vec::with_capacity(8 + header.len() + self.data.len());
        frame.extend(length(&header)?.to_le_bytes());
        frame.extend(length(&self.data)?.to_le_bytes());
        frame.extend(header);
        frame.extend(&self.data);
        Ok(frame)
    }

    pub fn read(input: &mut impl io::Read) -> io::Result<Self> {
        let mut lengths = [0; 8];
        input.read_exact(&mut lengths)?;
        let (header, data) = split(lengths);
        let mut bytes = vec![0; header];
        input.read_exact(&mut bytes)?;
        let mut message = Self::new(serde_json::from_slice(&bytes)?);
        message.data = vec![0; data];
        input.read_exact(&mut message.data)?;
        Ok(message)
    }

    async fn receive(input: &mut (impl AsyncRead + Unpin)) -> io::Result<Self> {
        let mut lengths = [0; 8];
        input.read_exact(&mut lengths).await?;
        let (header, data) = split(lengths);
        let mut bytes = vec![0; header];
        input.read_exact(&mut bytes).await?;
        let mut message = Self::new(serde_json::from_slice(&bytes)?);
        message.data = vec![0; data];
        input.read_exact(&mut message.data).await?;
        Ok(message)
    }
}

fn split(lengths: [u8; 8]) -> (usize, usize) {
    let [a, b, c, d, e, f, g, h] = lengths;
    (
        u32::from_le_bytes([a, b, c, d]) as usize,
        u32::from_le_bytes([e, f, g, h]) as usize,
    )
}

pub(crate) fn samples_to_bytes(samples: &[f32]) -> Vec<u8> {
    samples.iter().flat_map(|s| s.to_le_bytes()).collect()
}

pub(crate) fn bytes_to_samples(bytes: &[u8]) -> Vec<f32> {
    bytes
        .as_chunks::<4>()
        .0
        .iter()
        .map(|b| f32::from_le_bytes(*b))
        .collect()
}

/// Why a worker did not answer. `cause` is what a library wrote on stderr; it is logged and never
/// part of a message.
#[derive(Clone, Debug)]
pub(crate) struct WorkerError {
    pub message: String,
    pub cause: Option<String>,
}

impl WorkerError {
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            cause: None,
        }
    }

    fn stopped() -> Self {
        Self::new("Speech process stopped.")
    }
}

impl std::fmt::Display for WorkerError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)?;
        match &self.cause {
            Some(cause) => write!(f, " Cause: {cause}"),
            None => Ok(()),
        }
    }
}

type Answer = Result<Message, WorkerError>;
/// Takes what a worker sends before the answer of a request.
pub(crate) type OnPart = Box<dyn Fn(Message) + Send>;

struct State {
    alive: bool,
    pending: Option<oneshot::Sender<Answer>>,
    parts: Option<OnPart>,
}

struct Shared {
    state: Mutex<State>,
    /// Whether a request waits for its answer.
    busy: watch::Sender<bool>,
}

impl Shared {
    fn settle(&self, answer: Answer) {
        let pending = {
            let mut state = self.state.lock().expect("worker state");
            state.parts = None;
            state.pending.take()
        };
        self.busy.send_replace(false);
        if let Some(pending) = pending {
            let _ = pending.send(answer);
        }
    }

    fn fail(&self, error: WorkerError) {
        self.state.lock().expect("worker state").alive = false;
        self.settle(Err(error));
    }

    fn receive(&self, message: Message) {
        match message.header["type"].as_str() {
            Some("reply") => {
                let answer = match message.header["error"].as_str() {
                    Some(error) => Err(WorkerError::new(error)),
                    None => Ok(message),
                };
                self.settle(answer);
            }
            _ => {
                let state = self.state.lock().expect("worker state");
                if let Some(parts) = &state.parts {
                    parts(message);
                }
            }
        }
    }
}

pub(crate) struct WorkerOptions {
    /// The first argument of the hidden command.
    pub mode: &'static str,
    pub env: Vec<(&'static str, OsString)>,
}

/// A running worker. Dropping it kills the process.
pub(crate) struct Worker {
    shared: Arc<Shared>,
    outgoing: mpsc::UnboundedSender<Vec<u8>>,
    kill: watch::Sender<bool>,
    exited: watch::Receiver<bool>,
}

/// This program. On Linux through `/proc`, which still finds it after an update replaced the file.
fn own_program() -> io::Result<PathBuf> {
    if cfg!(target_os = "linux") {
        return Ok("/proc/self/exe".into());
    }
    std::env::current_exe()
}

impl Worker {
    pub fn start(options: WorkerOptions) -> Result<Self, WorkerError> {
        let mut child = own_program()
            .and_then(|program| {
                Command::new(program)
                    .arg(COMMAND)
                    .arg(options.mode)
                    .envs(options.env)
                    .stdin(Stdio::piped())
                    .stdout(Stdio::piped())
                    .stderr(Stdio::piped())
                    .kill_on_drop(true)
                    .spawn()
            })
            .map_err(|error| WorkerError::new(error.to_string()))?;
        let shared = Arc::new(Shared {
            state: Mutex::new(State {
                alive: true,
                pending: None,
                parts: None,
            }),
            busy: watch::Sender::new(false),
        });
        let (outgoing, mut queue) = mpsc::unbounded_channel::<Vec<u8>>();
        let (kill, killed) = watch::channel(false);
        let (gone, exited) = watch::channel(false);
        let mut stdin = child.stdin.take().expect("piped stdin");
        tokio::spawn(async move {
            // The worker ends when its input does, so the pipe stays open as long as the handle.
            while let Some(frame) = queue.recv().await {
                if stdin.write_all(&frame).await.is_err() || stdin.flush().await.is_err() {
                    break;
                }
            }
        });
        tokio::spawn(supervise(child, shared.clone(), killed, gone));
        Ok(Self {
            shared,
            outgoing,
            kill,
            exited,
        })
    }

    pub fn is_alive(&self) -> bool {
        self.shared.state.lock().expect("worker state").alive
    }

    pub fn is_busy(&self) -> bool {
        *self.shared.busy.borrow()
    }

    /// Sends a request and waits for its answer. Giving up the wait does not stop the worker.
    pub async fn request(&self, message: Message) -> Answer {
        self.request_with_parts(message, None).await
    }

    pub async fn request_with_parts(&self, message: Message, parts: Option<OnPart>) -> Answer {
        let frame = message
            .encode()
            .map_err(|error| WorkerError::new(error.to_string()))?;
        let answer = {
            let mut state = self.shared.state.lock().expect("worker state");
            if !state.alive {
                return Err(WorkerError::stopped());
            }
            if state.pending.is_some() {
                return Err(WorkerError::new("Speech process is busy."));
            }
            let (answer, received) = oneshot::channel();
            state.pending = Some(answer);
            state.parts = parts;
            self.shared.busy.send_replace(true);
            let _ = self.outgoing.send(frame);
            received
        };
        answer.await.unwrap_or_else(|_| Err(WorkerError::stopped()))
    }

    /// Sends a message that has no answer.
    pub fn notify(&self, message: &Message) {
        if self.is_alive()
            && let Ok(frame) = message.encode()
        {
            let _ = self.outgoing.send(frame);
        }
    }

    /// Waits until no request is running; false when one still is after `limit`.
    pub async fn settled(&self, limit: Duration) -> bool {
        let mut busy = self.shared.busy.subscribe();
        tokio::time::timeout(limit, busy.wait_for(|busy| !busy))
            .await
            .is_ok()
    }

    /// Kills the process without waiting for it. Never waits for running inference.
    pub fn stop(&self) {
        self.shared.fail(WorkerError::stopped());
        self.kill.send_replace(true);
    }

    /// Kills the process and waits until it is gone.
    pub async fn dispose(&self) {
        self.stop();
        self.exited().await;
    }

    pub async fn exited(&self) {
        let _ = self.exited.clone().wait_for(|gone| *gone).await;
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        self.stop();
    }
}

async fn supervise(
    mut child: Child,
    shared: Arc<Shared>,
    mut killed: watch::Receiver<bool>,
    gone: watch::Sender<bool>,
) {
    let mut stdout = tokio::io::BufReader::new(child.stdout.take().expect("piped stdout"));
    let mut stderr = child.stderr.take().expect("piped stderr");
    let tail = tokio::spawn(async move {
        let mut tail = Vec::new();
        let mut buffer = [0; 4096];
        while let Ok(read @ 1..) = stderr.read(&mut buffer).await {
            tail.extend_from_slice(&buffer[..read]);
            if tail.len() > 4 * STDERR_TAIL {
                tail.drain(..tail.len() - 4 * STDERR_TAIL);
            }
        }
        let text = String::from_utf8_lossy(&tail);
        let from = text
            .char_indices()
            .rev()
            .nth(STDERR_TAIL - 1)
            .map_or(0, |(at, _)| at);
        let text = text[from..].trim();
        (!text.is_empty()).then(|| text.to_owned())
    });
    let mut kill = async || {
        let _ = killed.wait_for(|killed| *killed).await;
    };
    let messages = async {
        while let Ok(message) = Message::receive(&mut stdout).await {
            shared.receive(message);
        }
    };
    tokio::select! {
        () = messages => {}
        () = kill() => {
            let _ = child.start_kill();
        }
    }
    // A worker that closed its output has nothing more to say; it may still have to be stopped.
    let status = tokio::select! {
        status = child.wait() => status,
        () = kill() => {
            let _ = child.start_kill();
            child.wait().await
        }
        () = tokio::time::sleep(Duration::from_secs(1)) => {
            let _ = child.start_kill();
            child.wait().await
        }
    };
    let error = WorkerError {
        message: format!("Speech process exited ({}).", describe(status)),
        cause: tail.await.ok().flatten(),
    };
    shared.fail(error);
    gone.send_replace(true);
}

fn describe(status: io::Result<std::process::ExitStatus>) -> String {
    let Ok(status) = status else {
        return "unknown".into();
    };
    #[cfg(unix)]
    if let Some(signal) = std::os::unix::process::ExitStatusExt::signal(&status) {
        return match signal {
            4 => "SIGILL".into(),
            6 => "SIGABRT".into(),
            7 => "SIGBUS".into(),
            8 => "SIGFPE".into(),
            9 => "SIGKILL".into(),
            11 => "SIGSEGV".into(),
            15 => "SIGTERM".into(),
            other => format!("signal {other}"),
        };
    }
    status
        .code()
        .map_or_else(|| "unknown".into(), |code| code.to_string())
}
