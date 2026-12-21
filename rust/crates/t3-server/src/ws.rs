//! `GET /ws`: Effect RPC over one WebSocket (`apps/server/src/ws.ts`, `effect/rpc/RpcServer.ts`).
//!
//! One JSON message per text frame. Requests run as tasks keyed by request id; `Interrupt`
//! aborts one. Acks are accepted and ignored (no ack window is advertised, so clients Ack every
//! chunk and nothing ever waits on them). The server answers `Ping` and also sends an
//! unsolicited `Pong` after 20 s without an outbound frame so idle proxies keep the socket.
//! A socket closes when its session is revoked or expires, and when its client stops reading.

use std::collections::HashMap;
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
    upgrade.on_upgrade(move |socket| connection(socket, state, Arc::new(session)))
}

type Tasks = Arc<Mutex<HashMap<RequestId, AbortHandle>>>;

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

fn lock(tasks: &Tasks) -> std::sync::MutexGuard<'_, HashMap<RequestId, AbortHandle>> {
    tasks
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

async fn connection(socket: WebSocket, state: SharedState, session: Arc<Session>) {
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
                    let handle = tokio::spawn(run_request(
                        state.clone(),
                        session.clone(),
                        tx.clone(),
                        tasks.clone(),
                        request,
                    ));
                    guard.insert(id, handle.abort_handle());
                }
                ClientMessage::Interrupt { request_id } => {
                    let fiber_id = lock(&tasks).remove(&request_id).map(|handle| {
                        handle.abort();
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
                ClientMessage::Ack { .. } | ClientMessage::Eof => {}
            }
        }
    }
    for (_, handle) in lock(&tasks).drain() {
        handle.abort();
    }
    crate::host::background::get().remove_rpc_client(&session.session_id, session.rpc_client_id);
    drop(tx);
    let _ = writer.await;
}

async fn run_request(
    state: SharedState,
    session: Arc<Session>,
    tx: Outbox,
    tasks: Tasks,
    request: t3_protocol::rpc::Request,
) {
    let id = request.id.clone();
    match rpc::dispatch(&state, &session, &request.tag, request.payload).await {
        Reply::Exit(exit) => {
            lock(&tasks).remove(&id);
            send(
                &tx,
                &ServerMessage::Exit {
                    request_id: id,
                    exit,
                },
            );
        }
        Reply::Stream(values) => {
            if !values.is_empty() {
                send(
                    &tx,
                    &ServerMessage::Chunk {
                        request_id: id,
                        values,
                    },
                );
            }
            // These streams stay open until the client interrupts them or the socket closes.
            std::future::pending::<()>().await;
        }
        Reply::Live(values, mut live) => {
            if !values.is_empty() {
                send(
                    &tx,
                    &ServerMessage::Chunk {
                        request_id: id.clone(),
                        values,
                    },
                );
            }
            while let Some(values) = live.recv().await {
                send(
                    &tx,
                    &ServerMessage::Chunk {
                        request_id: id.clone(),
                        values,
                    },
                );
            }
            // The live source fell behind or stopped: fail the stream so the client resubscribes.
            lock(&tasks).remove(&id);
            send(
                &tx,
                &ServerMessage::Exit {
                    request_id: id,
                    exit: rpc::die("The live stream ended; resubscribe."),
                },
            );
        }
        Reply::Feed(mut chunks) => {
            while let Some(values) = chunks.recv().await {
                send(
                    &tx,
                    &ServerMessage::Chunk {
                        request_id: id.clone(),
                        values,
                    },
                );
            }
            lock(&tasks).remove(&id);
            send(
                &tx,
                &ServerMessage::Exit {
                    request_id: id,
                    exit: Exit::Success { value: Value::Null },
                },
            );
        }
        Reply::FeedThenExit(mut chunks, exit) => {
            while let Some(values) = chunks.recv().await {
                send(
                    &tx,
                    &ServerMessage::Chunk {
                        request_id: id.clone(),
                        values,
                    },
                );
            }
            let exit = exit.await.unwrap_or(Exit::Success { value: Value::Null });
            lock(&tasks).remove(&id);
            send(
                &tx,
                &ServerMessage::Exit {
                    request_id: id,
                    exit,
                },
            );
        }
    }
}
