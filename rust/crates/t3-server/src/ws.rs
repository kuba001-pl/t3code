//! `GET /ws`: Effect RPC over one WebSocket (`apps/server/src/ws.ts`, `effect/rpc/RpcServer.ts`).
//!
//! One JSON message per text frame. Requests run as tasks keyed by request id; `Interrupt`
//! aborts one. A stream sends ahead of the client's Acks by at most its [`Window`]
//! (`terminal/OutputProtocol.ts`). The server answers `Ping` and also sends an
//! unsolicited `Pong` after 20 s without an outbound frame so idle proxies keep the socket.
//! A socket closes when its session is revoked or expires, and when its client stops reading.

use std::collections::{HashMap, VecDeque};
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::extract::ws::{
    Message, WebSocket, WebSocketUpgrade, rejection::WebSocketUpgradeRejection,
};
use axum::extract::{ConnectInfo, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use t3_protocol::rpc::{CauseReason, ClientMessage, Exit, RequestId, ServerMessage, encode_frame};
use tokio::sync::{Notify, mpsc};
use tokio::task::AbortHandle;

use crate::auth::{CredentialFailure, MCP_CLIENT_SUBJECT, Session};
use crate::rpc::{self, Reply};
use crate::settings_redaction::SettingsClient;
use crate::{SharedState, time};

const HEARTBEAT: Duration = Duration::from_secs(20);
/// How often an open socket re-checks that its session was not revoked.
const SESSION_RECHECK: Duration = Duration::from_secs(15);
/// Frames queued for a client that is not reading; past this the socket is closed.
const OUTBOX_FRAMES: usize = 1024;
const MAX_IN_FLIGHT: usize = 512;
/// `MAX_PENDING_CHUNKS` and `MAX_PENDING_BYTES`.
const MAX_PENDING_CHUNKS: usize = 8;
const MAX_PENDING_BYTES: usize = 64 * 1024;
/// `EVENT_OVERHEAD`: charged per event, so tiny ones cannot bypass the byte budget.
const EVENT_OVERHEAD: usize = 128;
/// `MAX_SOCKET_ACK_WINDOW`: chunks one Ack releases for a client that asked (`?ackWindow=`).
pub const MAX_ACK_WINDOW: usize = 4;
/// `SOCKET_BYTE_WINDOWED_STREAMS`.
const BYTE_WINDOWED: [&str; 2] = ["terminal.attach", "terminal.observe"];
/// `COUNT_WINDOWED_STREAMS`.
const COUNT_WINDOWED: [&str; 3] = [
    "subscribeServerConfig",
    "orchestration.subscribeShell",
    "orchestration.subscribeThread",
];
/// Live chunks held for a client that is not acknowledging; past this its stream ends and it
/// resubscribes.
const MAX_HELD_CHUNKS: usize = 4096;

pub async fn upgrade(
    State(state): State<SharedState>,
    Query(query): Query<HashMap<String, String>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    upgrade: Result<WebSocketUpgrade, WebSocketUpgradeRejection>,
) -> Response {
    if query.get("orchestrationProtocol").map(String::as_str) != Some("2") {
        return (
            StatusCode::UPGRADE_REQUIRED,
            axum::Json(json!({
                "code": "orchestration_protocol_incompatible",
                "message": "Update this client to one that supports orchestration protocol 2.",
                "orchestrationProtocolVersion": 2,
            })),
        )
            .into_response();
    }
    let ticket = query
        .get("wsTicket")
        .map(|t| t.trim().to_owned())
        .filter(|t| !t.is_empty());
    let inner = state.clone();
    let upload_route = crate::host::assets::serve::upload_route(&headers, peer);
    let session = state
        .read(move |connection| {
            Ok(match ticket {
                Some(ticket) => inner.auth.verify_websocket_ticket(connection, &ticket),
                None => inner.auth.authenticate(connection, &headers),
            })
        })
        .await
        .unwrap_or(Err(CredentialFailure::Invalid))
        .and_then(|session| {
            // MCP sessions never get the app socket.
            if session.subject == MCP_CLIENT_SUBJECT {
                Err(CredentialFailure::Invalid)
            } else {
                Ok(session)
            }
        });
    let mut session = match session {
        Ok(session) => session,
        Err(failure) => return crate::http::auth_failure(failure),
    };
    // Effect RPC numbers each socket's client; activity leases are keyed by it.
    static NEXT_RPC_CLIENT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    session.rpc_client_id = NEXT_RPC_CLIENT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    session.settings_client = SettingsClient::from_capabilities(
        query.get("clientCapabilities").map_or("", String::as_str),
    );
    session.upload_route = upload_route;
    let ack_window = query.get("ackWindow").map_or(1, |value| ack_window(value));
    let upgrade = match upgrade {
        Ok(upgrade) => upgrade,
        Err(rejection) => return rejection.into_response(),
    };
    let session_id = session.session_id.clone();
    let _ = state
        .write(move |connection| {
            connection.execute(
                "UPDATE auth_sessions SET last_connected_at = ?1 WHERE session_id = ?2",
                rusqlite::params![time::now_iso(), session_id],
            )
        })
        .await;
    upgrade.on_upgrade(move |socket| connection(socket, state, Arc::new(session), ack_window))
}

/// `parseSocketAckWindow`.
fn ack_window(value: &str) -> usize {
    if value.is_empty() || !value.bytes().all(|b| b.is_ascii_digit()) {
        return 1;
    }
    value
        .parse()
        .unwrap_or(MAX_ACK_WINDOW)
        .clamp(1, MAX_ACK_WINDOW)
}

/// A stream's chunks the client has not acknowledged yet.
struct Window {
    sizes: Mutex<VecDeque<usize>>,
    acknowledged: Notify,
    bytes: bool,
    max_chunks: usize,
    /// Chunks one Ack releases. Byte-windowed streams stay one for one, so large chunks cannot
    /// over-credit their cap.
    credit: usize,
}

impl Window {
    fn new(tag: &str, ack_window: usize) -> Self {
        let bytes = BYTE_WINDOWED.contains(&tag);
        // Without a window the next chunk waits for the last one's Ack.
        let windowed = bytes || ack_window > 1 || COUNT_WINDOWED.contains(&tag);
        Self {
            sizes: Mutex::default(),
            acknowledged: Notify::new(),
            bytes,
            max_chunks: if windowed { MAX_PENDING_CHUNKS } else { 1 },
            credit: if bytes { 1 } else { ack_window },
        }
    }

    fn is_full(&self) -> bool {
        let sizes = lock(&self.sizes);
        sizes.len() >= self.max_chunks || sizes.iter().sum::<usize>() >= MAX_PENDING_BYTES
    }

    fn acknowledge(&self) {
        let mut sizes = lock(&self.sizes);
        for _ in 0..self.credit {
            sizes.pop_front();
        }
        drop(sizes);
        self.acknowledged.notify_one();
    }

    /// Waits until another chunk may be sent.
    async fn ready(&self) {
        while self.is_full() {
            self.acknowledged.notified().await;
        }
    }

    fn sent(&self, values: &[Value]) {
        let size = if self.bytes { chunk_size(values) } else { 0 };
        lock(&self.sizes).push_back(size);
    }
}

/// `chunkSize`: every variable-size field a terminal event carries.
fn chunk_size(values: &[Value]) -> usize {
    let length = |value: &Value| value.as_str().map_or(0, str::len);
    values.iter().fold(EVENT_OVERHEAD, |total, event| {
        let mut size = EVENT_OVERHEAD + length(&event["threadId"]) + length(&event["terminalId"]);
        size += match event["type"].as_str() {
            Some("output") => length(&event["data"]),
            Some("error") => length(&event["message"]),
            Some("activity") => length(&event["label"]),
            Some("cleared") => length(&event["pendingControlSequence"]),
            _ => [
                "threadId",
                "terminalId",
                "history",
                "cwd",
                "worktreePath",
                "label",
                "sessionGeneration",
            ]
            .iter()
            .map(|key| length(&event["snapshot"][key]))
            .sum(),
        };
        total + size
    })
}

struct InFlight {
    abort: AbortHandle,
    window: Arc<Window>,
}

type Tasks = Arc<Mutex<HashMap<RequestId, InFlight>>>;

/// The socket's bounded send queue. A full queue means the client stopped reading: the socket is
/// closed rather than buffering without limit.
#[derive(Clone)]
struct Outbox {
    tx: mpsc::Sender<String>,
    overflow: Arc<Notify>,
}

fn send(outbox: &Outbox, message: &ServerMessage) {
    if let Err(mpsc::error::TrySendError::Full(_)) = outbox.tx.try_send(encode_frame(message)) {
        outbox.overflow.notify_one();
    }
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

async fn connection(
    socket: WebSocket,
    state: SharedState,
    session: Arc<Session>,
    ack_window: usize,
) {
    let _connected = state
        .host
        .connections
        .connect(&session.session_id, &state.auth.access_changes);
    let (mut sink, mut stream) = socket.split();
    let (tx, mut rx) = mpsc::channel::<String>(OUTBOX_FRAMES);
    let tx = Outbox {
        tx,
        overflow: Arc::new(Notify::new()),
    };
    let writer = tokio::spawn(async move {
        loop {
            let next = tokio::time::timeout(HEARTBEAT, rx.recv()).await;
            let text = match next {
                Ok(Some(text)) => text,
                Ok(None) => break,
                Err(_) => encode_frame(&ServerMessage::Pong),
            };
            if sink.send(Message::Text(text.into())).await.is_err() {
                break;
            }
        }
        let _ = sink.close().await;
    });

    let tasks: Tasks = Arc::default();
    let mut next_fiber_id: u64 = 1;
    let mut recheck = tokio::time::interval(SESSION_RECHECK);
    recheck.tick().await;
    loop {
        let message = tokio::select! {
            message = stream.next() => message,
            () = tx.overflow.notified() => break,
            _ = recheck.tick() => {
                let (inner, current) = (state.clone(), session.clone());
                let live = state
                    .read(move |connection| Ok(inner.auth.session_is_live(connection, &current)))
                    .await
                    .unwrap_or(false);
                if live {
                    continue;
                }
                break;
            }
        };
        let Some(Ok(message)) = message else {
            break;
        };
        let text = match message {
            Message::Text(text) => text,
            Message::Close(_) => break,
            _ => continue,
        };
        let raw: Value = match serde_json::from_str(text.as_str()) {
            Ok(raw) => raw,
            Err(error) => {
                send(
                    &tx,
                    &ServerMessage::Defect {
                        defect: json!({"name": "Error", "message": format!("Invalid JSON: {error}")}),
                    },
                );
                continue;
            }
        };
        let messages = match raw {
            Value::Array(items) => items,
            other => vec![other],
        };
        for raw in messages {
            let Ok(message) = serde_json::from_value::<ClientMessage>(raw.clone()) else {
                let id = raw
                    .get("id")
                    .map_or_else(|| "undefined".to_owned(), Value::to_string);
                send(
                    &tx,
                    &ServerMessage::Defect {
                        defect: json!({"name": "Error", "message": format!("Invalid request id: {id}")}),
                    },
                );
                continue;
            };
            match message {
                ClientMessage::Request(request) => {
                    let id = request.id.clone();
                    // Held across the spawn so a fast request cannot finish (and unregister)
                    // before it is registered.
                    let mut guard = lock(&tasks);
                    let refusal = if guard.contains_key(&id) {
                        Some("Duplicate request id")
                    } else if guard.len() >= MAX_IN_FLIGHT {
                        Some("Too many concurrent requests")
                    } else {
                        None
                    };
                    if let Some(reason) = refusal {
                        drop(guard);
                        send(
                            &tx,
                            &ServerMessage::Exit {
                                request_id: id,
                                exit: rpc::die(reason),
                            },
                        );
                        continue;
                    }
                    let window = Arc::new(Window::new(&request.tag, ack_window));
                    let handle = tokio::spawn(run_request(
                        state.clone(),
                        session.clone(),
                        Stream {
                            id: id.clone(),
                            outbox: tx.clone(),
                            window: window.clone(),
                        },
                        tasks.clone(),
                        request,
                    ));
                    guard.insert(
                        id,
                        InFlight {
                            abort: handle.abort_handle(),
                            window,
                        },
                    );
                }
                ClientMessage::Interrupt { request_id } => {
                    let fiber_id = lock(&tasks).remove(&request_id).map(|task| {
                        task.abort.abort();
                        next_fiber_id += 1;
                        next_fiber_id
                    });
                    send(
                        &tx,
                        &ServerMessage::Exit {
                            request_id,
                            exit: Exit::Failure {
                                cause: vec![CauseReason::Interrupt { fiber_id }],
                            },
                        },
                    );
                }
                ClientMessage::Ping => send(&tx, &ServerMessage::Pong),
                ClientMessage::Ack { request_id } => {
                    if let Some(task) = lock(&tasks).get(&request_id) {
                        task.window.acknowledge();
                    }
                }
                ClientMessage::Eof => {}
            }
        }
    }
    for (_, task) in lock(&tasks).drain() {
        task.abort.abort();
    }
    crate::host::background::get().remove_rpc_client(&session.session_id, session.rpc_client_id);
    drop(tx);
    let _ = writer.await;
}

/// One request's way back to its client.
struct Stream {
    id: RequestId,
    outbox: Outbox,
    window: Arc<Window>,
}

impl Stream {
    /// Sends a chunk once the client has acknowledged enough of the earlier ones.
    async fn chunk(&self, values: Vec<Value>) {
        if values.is_empty() {
            return;
        }
        self.window.ready().await;
        self.window.sent(&values);
        send(
            &self.outbox,
            &ServerMessage::Chunk {
                request_id: self.id.clone(),
                values,
            },
        );
    }

    fn exit(&self, tasks: &Tasks, exit: Exit) {
        lock(tasks).remove(&self.id);
        send(
            &self.outbox,
            &ServerMessage::Exit {
                request_id: self.id.clone(),
                exit,
            },
        );
    }

    /// Sends a live source's chunks until it ends or outruns its client. What arrives while the
    /// window is full goes out as one chunk, as an Effect stream batches its buffer.
    async fn follow(&self, mut live: crate::orchestration::live::Chunks) {
        while let Some(mut values) = live.recv().await {
            while self.window.is_full() {
                if live.len() > MAX_HELD_CHUNKS {
                    return;
                }
                tokio::select! {
                    () = self.window.ready() => {}
                    () = tokio::time::sleep(Duration::from_secs(1)) => {}
                }
                while let Ok(more) = live.try_recv() {
                    values.extend(more);
                }
                if values.len() > MAX_HELD_CHUNKS {
                    return;
                }
            }
            self.chunk(values).await;
        }
    }
}

async fn run_request(
    state: SharedState,
    session: Arc<Session>,
    stream: Stream,
    tasks: Tasks,
    request: t3_protocol::rpc::Request,
) {
    match rpc::dispatch(&state, &session, &request.tag, request.payload).await {
        Reply::Exit(exit) => stream.exit(&tasks, exit),
        Reply::Stream(values) => {
            stream.chunk(values).await;
            // These streams stay open until the client interrupts them or the socket closes.
            std::future::pending::<()>().await;
        }
        Reply::Live(values, live) => {
            stream.chunk(values).await;
            stream.follow(live).await;
            // The live source fell behind or stopped: fail the stream so the client resubscribes.
            stream.exit(&tasks, rpc::die("The live stream ended; resubscribe."));
        }
        Reply::Feed(mut chunks) => {
            while let Some(values) = chunks.recv().await {
                stream.chunk(values).await;
            }
            stream.exit(&tasks, Exit::Success { value: Value::Null });
        }
        Reply::FeedThenExit(mut chunks, exit) => {
            while let Some(values) = chunks.recv().await {
                stream.chunk(values).await;
            }
            let exit = exit.await.unwrap_or(Exit::Success { value: Value::Null });
            stream.exit(&tasks, exit);
        }
    }
}
