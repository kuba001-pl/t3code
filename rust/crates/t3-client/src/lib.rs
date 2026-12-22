//! Client for a T3 Code server's WebSocket RPC (`/ws`, Effect RPC over JSON).
//!
//! [`Client::connect`] opens one socket and multiplexes unary calls and streams over it with
//! numeric request ids. The client acks every stream chunk, joins split frames, pings an idle
//! socket, and on socket loss reconnects with backoff and resubscribes every open stream (each
//! stream then reports [`StreamEvent::Resubscribed`] and starts over with a fresh snapshot).
//! In-flight unary calls fail with [`CallError::Disconnected`], as in the TS client.

mod connection;
pub mod http;
pub mod store;

use std::collections::VecDeque;
use std::marker::PhantomData;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::Value;
use t3_protocol::commands::{Command, DispatchResult, ThreadLaunch, ThreadLaunchResult};
use t3_protocol::config::{ProbeResult, ServerConfigStreamEvent, SubscribeServerConfigInput};
use t3_protocol::errors::RpcError;
use t3_protocol::http::HttpError;
use t3_protocol::methods;
use t3_protocol::rpc::CauseReason;
use t3_protocol::shell::{ShellStreamItem, SubscribeShellInput};
use t3_protocol::thread::{SubscribeThreadInput, ThreadStreamItem};
use tokio::sync::{mpsc, oneshot, watch};
use url::Url;

pub use t3_protocol;

/// Which way a raw frame went, for [`ConnectOptions::frame_tap`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Direction {
    Sent,
    Received,
}

/// Observes every whole text frame (split parts already joined).
pub type FrameTap = Arc<dyn Fn(Direction, &str) + Send + Sync>;

#[derive(Clone)]
pub struct ConnectOptions {
    /// The server's HTTP origin, e.g. `http://127.0.0.1:3773`. `/ws` is appended.
    pub base_url: Url,
    /// Bearer access token from [`http::pair`].
    pub token: Option<String>,
    /// Send a ping after this long without inbound frames.
    pub ping_idle: Duration,
    /// Drop the socket when nothing arrives this long after the first unanswered ping.
    pub ping_timeout: Duration,
    /// Reconnect and resubscribe after socket loss.
    pub reconnect: bool,
    pub frame_tap: Option<FrameTap>,
}

impl ConnectOptions {
    /// The TS client's keepalive: ping after 5 s idle, give up 15 s after an unanswered ping.
    pub fn new(base_url: Url, token: Option<String>) -> Self {
        Self {
            base_url,
            token,
            ping_idle: Duration::from_secs(5),
            ping_timeout: Duration::from_secs(15),
            reconnect: true,
            frame_tap: None,
        }
    }
}

impl std::fmt::Debug for ConnectOptions {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ConnectOptions")
            .field("base_url", &self.base_url.as_str())
            .field("token", &self.token.as_ref().map(|_| "<redacted>"))
            .field("ping_idle", &self.ping_idle)
            .field("ping_timeout", &self.ping_timeout)
            .field("reconnect", &self.reconnect)
            .finish_non_exhaustive()
    }
}

#[derive(Debug, thiserror::Error)]
pub enum ConnectError {
    #[error("invalid server URL: {0}")]
    Url(String),
    /// The upgrade was refused: 401 for bad credentials, 426 for a protocol mismatch.
    #[error("WebSocket upgrade refused with HTTP {status}: {body:?}")]
    Rejected {
        status: u16,
        body: Option<Box<HttpError>>,
    },
    #[error("WebSocket connection failed: {0}")]
    Transport(String),
}

impl ConnectError {
    /// Retrying can't help: bad credentials, missing permission, or a protocol mismatch. Every
    /// other refusal (e.g. a relay's 502 while the server restarts) is transient, as in the TS
    /// driver.
    fn is_final(&self) -> bool {
        match self {
            Self::Url(_) => true,
            Self::Rejected { status, .. } => matches!(status, 401 | 403 | 426),
            Self::Transport(_) => false,
        }
    }
}

#[derive(Debug, Clone, thiserror::Error)]
pub enum CallError {
    /// A typed failure from the method's error schema.
    #[error("RPC failed: {}", .0.message().unwrap_or("typed error"))]
    Failed(Box<RpcError>),
    /// A defect, e.g. an unknown method or a payload the server could not decode.
    #[error("RPC defect: {0}")]
    Defect(Value),
    #[error("RPC interrupted")]
    Interrupted,
    /// The socket dropped while the call was in flight.
    #[error("disconnected")]
    Disconnected,
    /// Reconnecting was refused for good (401, 403 or 426); the client stopped.
    #[error("server refused the connection with HTTP {0}")]
    Refused(u16),
    /// The client shut down.
    #[error("client closed")]
    Closed,
    #[error("could not decode the response: {0}")]
    Decode(String),
}

impl CallError {
    fn from_cause(cause: Vec<CauseReason>) -> Self {
        let mut die = None;
        for reason in cause {
            match reason {
                CauseReason::Fail { error } => {
                    return match serde_json::from_value(error) {
                        Ok(error) => Self::Failed(Box::new(error)),
                        Err(error) => Self::Decode(error.to_string()),
                    };
                }
                CauseReason::Die { defect } => die = die.or(Some(defect)),
                CauseReason::Interrupt { .. } => {}
            }
        }
        die.map_or(Self::Interrupted, Self::Defect)
    }
}

/// Request ids come from one process-global counter, so they never repeat across sockets.
static NEXT_REQUEST_ID: AtomicU64 = AtomicU64::new(1);

fn next_request_id() -> u64 {
    NEXT_REQUEST_ID.fetch_add(1, Ordering::Relaxed)
}

enum Op {
    Call {
        id: u64,
        method: String,
        payload: Value,
        reply: oneshot::Sender<Result<Value, CallError>>,
    },
    Stream {
        id: u64,
        method: String,
        payload: Value,
        items: mpsc::UnboundedSender<StreamMsg>,
        resume: Option<ResumeCursor>,
        once: bool,
    },
    /// Drop a call or stream; the server is told to stop it.
    Interrupt { id: u64 },
    /// The consumer took a chunk: let the server send the next one. Stale generations (chunks from
    /// a socket that has since been replaced) are dropped.
    Ack { id: u64, generation: u64 },
}

enum StreamMsg {
    Chunk { values: Vec<Value>, generation: u64 },
    Resubscribed,
    End(Result<(), CallError>),
}

/// The socket's state, for showing a reconnect in the UI.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConnectionStatus {
    Connected,
    /// The socket dropped; the client is retrying with backoff.
    Reconnecting,
    /// The client gave up (credentials refused, or reconnect off) or shut down.
    Closed,
}

/// A connected client. Cheap to clone; the connection closes when every clone is dropped.
#[derive(Clone)]
pub struct Client {
    ops: mpsc::UnboundedSender<Op>,
    status: watch::Receiver<ConnectionStatus>,
}

impl Client {
    /// Opens the socket. Fails if the first upgrade fails; later drops reconnect in the background.
    pub async fn connect(options: ConnectOptions) -> Result<Self, ConnectError> {
        let socket = connection::open_with_timeout(&options).await?;
        let (ops, rx) = mpsc::unbounded_channel();
        let (status_tx, status) = watch::channel(ConnectionStatus::Connected);
        tokio::spawn(connection::run(options, socket, rx, status_tx));
        Ok(Self { ops, status })
    }

    /// Follows the socket's state. The first value is the current one.
    pub fn status(&self) -> watch::Receiver<ConnectionStatus> {
        self.status.clone()
    }

    /// A unary call.
    pub async fn call<R: DeserializeOwned>(
        &self,
        method: &str,
        payload: impl Serialize,
    ) -> Result<R, CallError> {
        let payload =
            serde_json::to_value(payload).map_err(|e| CallError::Decode(e.to_string()))?;
        let (reply, response) = oneshot::channel();
        let id = next_request_id();
        self.ops
            .send(Op::Call {
                id,
                method: method.to_owned(),
                payload,
                reply,
            })
            .map_err(|_| CallError::Closed)?;
        let mut guard = InterruptOnDrop {
            ops: &self.ops,
            id,
            armed: true,
        };
        let value = response.await;
        guard.armed = false;
        let value = value.map_err(|_| CallError::Closed)??;
        serde_json::from_value(value).map_err(|e| CallError::Decode(e.to_string()))
    }

    /// A stream subscription. Dropping the [`Subscription`] unsubscribes.
    pub fn stream<T: DeserializeOwned>(
        &self,
        method: &str,
        payload: impl Serialize,
    ) -> Result<Subscription<T>, CallError> {
        self.open_stream(method, payload, None, false)
    }

    /// A command that streams its progress. A lost socket ends it with
    /// [`CallError::Disconnected`] instead of asking again, which would run it twice.
    pub fn stream_once<T: DeserializeOwned>(
        &self,
        method: &str,
        payload: impl Serialize,
    ) -> Result<Subscription<T>, CallError> {
        self.open_stream(method, payload, None, true)
    }

    fn open_stream<T: DeserializeOwned>(
        &self,
        method: &str,
        payload: impl Serialize,
        resume: Option<ResumeCursor>,
        once: bool,
    ) -> Result<Subscription<T>, CallError> {
        let payload =
            serde_json::to_value(payload).map_err(|e| CallError::Decode(e.to_string()))?;
        let id = next_request_id();
        let (items, rx) = mpsc::unbounded_channel();
        self.ops
            .send(Op::Stream {
                id,
                method: method.to_owned(),
                payload,
                items,
                resume,
                once,
            })
            .map_err(|_| CallError::Closed)?;
        Ok(Subscription {
            id,
            rx,
            ops: self.ops.clone(),
            buffered: VecDeque::new(),
            done: false,
            item: PhantomData,
        })
    }

    /// `server.probe`: liveness and server clock.
    pub async fn probe(&self) -> Result<ProbeResult, CallError> {
        self.call(methods::SERVER_PROBE, serde_json::json!({}))
            .await
    }

    /// Config, providers and models. Asks for no compact forms; the first item is a snapshot.
    pub fn subscribe_server_config(
        &self,
    ) -> Result<Subscription<ServerConfigStreamEvent>, CallError> {
        self.stream(
            methods::SUBSCRIBE_SERVER_CONFIG,
            SubscribeServerConfigInput::default(),
        )
    }

    /// Projects and threads: an authoritative snapshot, `synchronized`, then deltas.
    pub fn subscribe_shell(&self) -> Result<Subscription<ShellStreamItem>, CallError> {
        let input = SubscribeShellInput {
            request_completion_marker: Some(true),
            ..SubscribeShellInput::default()
        };
        self.stream(methods::SUBSCRIBE_SHELL, input)
    }

    /// One thread: a full snapshot, `synchronized`, then whole-entity events.
    pub fn subscribe_thread(
        &self,
        thread_id: &str,
    ) -> Result<Subscription<ThreadStreamItem>, CallError> {
        self.stream(
            methods::SUBSCRIBE_THREAD,
            SubscribeThreadInput::new(thread_id),
        )
    }

    /// One thread with the options the desktop app uses: streamed text as append-only deltas,
    /// and after a socket loss a replay from `resume` instead of a fresh snapshot.
    pub fn subscribe_thread_with(
        &self,
        thread_id: &str,
        options: ThreadSubscribeOptions,
    ) -> Result<Subscription<ThreadStreamItem>, CallError> {
        let mut input = SubscribeThreadInput::new(thread_id);
        if options.text_deltas {
            input
                .extra
                .insert("acceptTextDeltas".into(), Value::Bool(true));
        }
        self.open_stream(methods::SUBSCRIBE_THREAD, input, options.resume, false)
    }

    /// `orchestration.dispatchCommand`.
    pub async fn dispatch(&self, command: &Command) -> Result<DispatchResult, CallError> {
        self.call(methods::DISPATCH_COMMAND, command).await
    }

    /// `orchestration.launchThread`: a new thread and its first turn.
    pub async fn launch_thread(
        &self,
        launch: &ThreadLaunch,
    ) -> Result<ThreadLaunchResult, CallError> {
        self.call(methods::LAUNCH_THREAD, launch).await
    }
}

/// What [`Client::subscribe_thread_with`] opts into.
#[derive(Debug, Clone, Default)]
pub struct ThreadSubscribeOptions {
    /// `acceptTextDeltas`: offsets count UTF-16 units (see `t3_protocol::utf16`).
    pub text_deltas: bool,
    pub resume: Option<ResumeCursor>,
}

/// The last sequence the consumer applied, shared with the socket task. A stream re-requested
/// after socket loss asks the server to replay from it (`afterSequence`); the server answers with
/// a snapshot when it can't. Zero means "no rows held": a fresh snapshot.
#[derive(Debug, Clone, Default)]
pub struct ResumeCursor(Arc<AtomicU64>);

impl ResumeCursor {
    /// Set only after the items up to `sequence` are applied, so a replay never skips one.
    pub fn set(&self, sequence: u64) {
        self.0.store(sequence, Ordering::Relaxed);
    }

    pub fn get(&self) -> u64 {
        self.0.load(Ordering::Relaxed)
    }
}

/// Tells the server to stop a call whose caller went away before it finished.
struct InterruptOnDrop<'a> {
    ops: &'a mpsc::UnboundedSender<Op>,
    id: u64,
    armed: bool,
}

impl Drop for InterruptOnDrop<'_> {
    fn drop(&mut self) {
        if self.armed {
            let _ = self.ops.send(Op::Interrupt { id: self.id });
        }
    }
}

/// What a subscription yields.
#[derive(Debug, Clone, PartialEq)]
pub enum StreamEvent<T> {
    Item(T),
    /// The socket was replaced and the stream re-requested; a fresh snapshot follows.
    Resubscribed,
}

pub struct Subscription<T> {
    id: u64,
    rx: mpsc::UnboundedReceiver<StreamMsg>,
    ops: mpsc::UnboundedSender<Op>,
    /// The rest of the chunk being consumed. The next chunk is acked (and so sent by the server)
    /// only once this one is taken, which bounds memory like the TS client's 16-item queue.
    buffered: VecDeque<Value>,
    done: bool,
    item: PhantomData<fn() -> T>,
}

impl<T: DeserializeOwned> Subscription<T> {
    /// The next event; `None` once the stream ended. A failure is reported once, then `None`.
    /// An item that fails to decode is reported as [`CallError::Decode`] and the stream goes on.
    pub async fn next(&mut self) -> Option<Result<StreamEvent<T>, CallError>> {
        loop {
            if let Some(value) = self.buffered.pop_front() {
                return Some(
                    serde_json::from_value(value)
                        .map(StreamEvent::Item)
                        .map_err(|e| CallError::Decode(e.to_string())),
                );
            }
            if self.done {
                return None;
            }
            let Some(message) = self.rx.recv().await else {
                self.done = true;
                return Some(Err(CallError::Closed));
            };
            match message {
                StreamMsg::Chunk { values, generation } => {
                    self.buffered.extend(values);
                    let _ = self.ops.send(Op::Ack {
                        id: self.id,
                        generation,
                    });
                }
                StreamMsg::Resubscribed => {
                    // Items left from the old socket are superseded by the fresh snapshot.
                    self.buffered.clear();
                    return Some(Ok(StreamEvent::Resubscribed));
                }
                StreamMsg::End(result) => {
                    self.done = true;
                    if let Err(error) = result {
                        return Some(Err(error));
                    }
                }
            }
        }
    }
}

impl<T> Drop for Subscription<T> {
    fn drop(&mut self) {
        if !self.done {
            let _ = self.ops.send(Op::Interrupt { id: self.id });
        }
    }
}
