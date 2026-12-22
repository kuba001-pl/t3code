//! `GET /api/preview/tunnel` (`apps/server/src/preview/PreviewTunnel.ts`): carries a remote
//! desktop's preview traffic to this machine's loopback ports, one TCP connection per WebSocket.
//! Raw bytes, so pages keep their own origin, HMR sockets and TLS.

use std::collections::HashMap;
use std::time::Duration;

use axum::Router;
use axum::extract::ws::rejection::WebSocketUpgradeRejection;
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use futures_util::{SinkExt, StreamExt};
use serde_json::{Map, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::broadcast::error::RecvError;

use super::managed_policy;
use crate::SharedState;

const OPERATE: &str = "terminal:operate";
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
/// Marks a refusal about the port itself, so a client can tell "nothing listens there" from a
/// proxy answering because the environment is down.
const PORT_REFUSED: &str = "x-t3-tunnel-port-refused";
/// Marks a refusal because the tunnel is switched off here, by the setting or by policy.
const DISABLED: &str = "x-t3-tunnel-disabled";
const PLAIN: [(&str, &str); 1] = [("content-type", "text/plain")];

pub fn routes() -> Router<SharedState> {
    Router::new().route("/api/preview/tunnel", get(tunnel))
}

/// `allowsPreviewTunnel`.
fn allowed(settings: &Map<String, Value>) -> bool {
    settings.get("enablePreviewTunnel") != Some(&Value::Bool(false))
        && managed_policy::current()
            .is_none_or(|policy| policy.document["limits"]["previewTunnel"] != false)
}

async fn tunnel(
    State(state): State<SharedState>,
    Query(query): Query<HashMap<String, String>>,
    headers: HeaderMap,
    upgrade: Result<WebSocketUpgrade, WebSocketUpgradeRejection>,
) -> Response {
    let port = query
        .get("port")
        .and_then(|port| port.trim().parse::<u16>().ok())
        .filter(|port| *port > 0);
    let (Some(port), Ok(upgrade)) = (port, upgrade) else {
        return (StatusCode::BAD_REQUEST, PLAIN, "Bad Request").into_response();
    };
    let session = match crate::http::authenticate_media(&state, &headers, &query, OPERATE).await {
        Ok(session) => session,
        Err(response) => return response,
    };
    // Subscribed before the setting is read, so a switch-off while dialling is not missed.
    let mut changes = state.host.settings.subscribe();
    if !allowed(&state.host.settings.get()) {
        return refuse(
            StatusCode::FORBIDDEN,
            DISABLED,
            "The preview tunnel is turned off on this T3 Code server.".to_owned(),
        );
    }
    // Tunnelling to this server would hand the page an unauthenticated loopback client.
    if port == state.port {
        return refuse(
            StatusCode::FORBIDDEN,
            PORT_REFUSED,
            format!("Port {port} is this T3 Code server's own port."),
        );
    }
    // Dialled before the upgrade so a dead port fails the handshake instead of an open socket.
    // Not a 502 then: Cloudflare, in front of T3 Connect, swaps an origin's for its own page.
    let Some(upstream) = dial(port).await else {
        return refuse(
            StatusCode::NOT_FOUND,
            PORT_REFUSED,
            format!("Nothing accepted a connection on loopback port {port}."),
        );
    };
    let settings_of = state.clone();
    let turned_off = async move {
        loop {
            match changes.recv().await {
                Ok(settings) if !allowed(&settings) => return,
                Ok(_) => {}
                Err(RecvError::Closed) => return,
                Err(RecvError::Lagged(_)) if !allowed(&settings_of.host.settings.get()) => return,
                Err(RecvError::Lagged(_)) => {}
            }
        }
    };
    // Raw TCP into the host, so it closes with its session as the RPC socket does.
    let ended = async move {
        tokio::select! {
            () = turned_off => {}
            () = crate::http::session_ended(state, session) => {}
        }
    };
    upgrade.on_upgrade(move |client| pump(client, upstream, ended))
}

fn refuse(status: StatusCode, marker: &'static str, message: String) -> Response {
    (status, PLAIN, [(marker, "1")], message).into_response()
}

async fn dial(port: u16) -> Option<TcpStream> {
    for host in ["127.0.0.1", "::1"] {
        let connected = tokio::time::timeout(CONNECT_TIMEOUT, TcpStream::connect((host, port)));
        if let Ok(Ok(stream)) = connected.await {
            let _ = stream.set_nodelay(true);
            return Some(stream);
        }
    }
    None
}

/// Copies both ways until either side or `ended` does.
async fn pump(client: WebSocket, upstream: TcpStream, ended: impl Future<Output = ()>) {
    let (mut to_client, mut from_client) = client.split();
    let (mut from_host, mut to_host) = upstream.into_split();
    let down = async {
        let mut buffer = vec![0; 64 * 1024];
        while let Ok(read) = from_host.read(&mut buffer).await {
            let bytes = axum::body::Bytes::copy_from_slice(&buffer[..read]);
            if read == 0 || to_client.send(Message::Binary(bytes)).await.is_err() {
                break;
            }
        }
    };
    let up = async {
        while let Some(Ok(message)) = from_client.next().await {
            let written = match message {
                Message::Binary(bytes) => to_host.write_all(&bytes).await,
                Message::Text(text) => to_host.write_all(text.as_bytes()).await,
                Message::Close(_) => break,
                Message::Ping(_) | Message::Pong(_) => Ok(()),
            };
            if written.is_err() {
                break;
            }
        }
    };
    tokio::select! {
        () = down => {}
        () = up => {}
        () = ended => {}
    }
    crate::ws::end(&mut to_client).await;
}
