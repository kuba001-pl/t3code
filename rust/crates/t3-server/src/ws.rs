//! `GET /ws`: Effect RPC over one WebSocket (`apps/server/src/ws.ts`, `effect/rpc/RpcServer.ts`).
//!
//! One JSON message per text frame. Requests run as tasks keyed by request id; `Interrupt`
//! aborts one. Acks are accepted and ignored (no ack window is advertised, so clients Ack every
//! chunk and nothing ever waits on them). The server answers `Ping` and also sends an
//! unsolicited `Pong` after 20 s without an outbound frame so idle proxies keep the socket.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::extract::ws::{
    Message, WebSocket, WebSocketUpgrade, rejection::WebSocketUpgradeRejection,
};
use axum::extract::{Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use t3_protocol::rpc::{CauseReason, ClientMessage, Exit, RequestId, ServerMessage, encode_frame};
use tokio::sync::mpsc;
use tokio::task::AbortHandle;

use crate::auth::{CredentialFailure, Session};
use crate::rpc::{self, Reply};
use crate::{SharedState, time};

const HEARTBEAT: Duration = Duration::from_secs(20);

pub async fn upgrade(
    State(state): State<SharedState>,
    Query(query): Query<HashMap<String, String>>,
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
            if session.subject == "mcp-client" {
                Err(CredentialFailure::Invalid)
            } else {
                Ok(session)
            }
        });
    let session = match session {
        Ok(session) => session,
        Err(failure) => return crate::http::auth_failure(failure),
    };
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

fn send(tx: &mpsc::UnboundedSender<String>, message: &ServerMessage) {
    let _ = tx.send(encode_frame(message));
}

fn lock(tasks: &Tasks) -> std::sync::MutexGuard<'_, HashMap<RequestId, AbortHandle>> {
    tasks
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

async fn connection(socket: WebSocket, state: SharedState, session: Arc<Session>) {
    let (mut sink, mut stream) = socket.split();
    let (tx, mut rx) = mpsc::unbounded_channel::<String>();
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
    while let Some(Ok(message)) = stream.next().await {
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
                    if guard.contains_key(&id) {
                        drop(guard);
                        send(
                            &tx,
                            &ServerMessage::Exit {
                                request_id: id,
                                exit: rpc::die("Duplicate request id"),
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
    drop(tx);
    let _ = writer.await;
}

async fn run_request(
    state: SharedState,
    session: Arc<Session>,
    tx: mpsc::UnboundedSender<String>,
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
            // These streams stay open until the client interrupts them or the socket closes;
            // live updates arrive with the command slices.
            std::future::pending::<()>().await;
        }
    }
}
