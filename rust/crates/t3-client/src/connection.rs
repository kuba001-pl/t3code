//! The socket task: one per [`crate::Client`], owning the WebSocket and every pending request.

use std::collections::HashMap;
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use serde_json::Value;
use t3_protocol::frame_parts::FramePartJoiner;
use t3_protocol::http::{ORCHESTRATION_PROTOCOL_VERSION, WEBSOCKET_PATH};
use t3_protocol::rpc::{self, ClientMessage, Exit, Request, RequestId, ServerMessage};
use tokio::net::TcpStream;
use tokio::sync::{mpsc, oneshot, watch};
use tokio::time::{Instant, sleep_until};
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::header::AUTHORIZATION;
use tokio_tungstenite::tungstenite::{self, Message};
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream};
use url::Url;

use crate::{
    CallError, ConnectError, ConnectOptions, ConnectionStatus, Direction, Op, ResumeCursor,
    StreamMsg,
};

type Socket = WebSocketStream<MaybeTlsStream<TcpStream>>;

/// Wire shapes this client understands (`C/environment.ts:19-24`).
const CLIENT_CAPABILITIES: &str = "settingsSecretReferences,httpUsageLimitSources";
const MAX_BACKOFF: Duration = Duration::from_secs(10);
/// A relay can accept TCP and then stall the TLS or upgrade step; never wait on it forever.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);

/// `ws(s)://host[/base]/ws?orchestrationProtocol=2&clientCapabilities=…&frameParts=1`. No
/// `ackWindow`, so the server expects one Ack per chunk.
pub(crate) fn socket_url(base: &Url) -> Result<Url, ConnectError> {
    let mut url = base.clone();
    let scheme = match url.scheme() {
        "http" | "ws" => "ws",
        "https" | "wss" => "wss",
        other => return Err(ConnectError::Url(format!("unsupported scheme {other}"))),
    };
    url.set_scheme(scheme)
        .map_err(|()| ConnectError::Url(base.to_string()))?;
    let path = format!("{}{WEBSOCKET_PATH}", url.path().trim_end_matches('/'));
    url.set_path(&path);
    url.set_fragment(None);
    url.set_query(None);
    url.query_pairs_mut()
        .append_pair(
            "orchestrationProtocol",
            &ORCHESTRATION_PROTOCOL_VERSION.to_string(),
        )
        .append_pair("clientCapabilities", CLIENT_CAPABILITIES)
        .append_pair("frameParts", "1");
    Ok(url)
}

pub(crate) async fn open_with_timeout(options: &ConnectOptions) -> Result<Socket, ConnectError> {
    tokio::time::timeout(CONNECT_TIMEOUT, open(options))
        .await
        .unwrap_or_else(|_| Err(ConnectError::Transport("connect timed out".into())))
}

async fn open(options: &ConnectOptions) -> Result<Socket, ConnectError> {
    let url = socket_url(&options.base_url)?;
    let mut request = url
        .as_str()
        .into_client_request()
        .map_err(|e| ConnectError::Url(e.to_string()))?;
    if let Some(token) = &options.token {
        let value = format!("Bearer {token}")
            .parse()
            .map_err(|_| ConnectError::Url("token is not a valid header value".into()))?;
        request.headers_mut().insert(AUTHORIZATION, value);
    }
    match tokio_tungstenite::connect_async(request).await {
        Ok((socket, _)) => Ok(socket),
        Err(tungstenite::Error::Http(response)) => Err(ConnectError::Rejected {
            status: response.status().as_u16(),
            body: response
                .body()
                .as_deref()
                .and_then(|body| serde_json::from_slice(body).ok())
                .map(Box::new),
        }),
        Err(error) => Err(ConnectError::Transport(error.to_string())),
    }
}

/// A write failed: the socket is gone and the task reconnects.
struct SocketGone;

struct OpenStream {
    method: String,
    payload: Value,
    items: mpsc::UnboundedSender<StreamMsg>,
    /// Requested on some socket already, so a resubscribe is news to the consumer.
    sent: bool,
    /// A resubscribe asks to replay from here (`afterSequence`) instead of a fresh snapshot.
    resume: Option<ResumeCursor>,
    /// Asking again would run a command twice: the stream ends with its socket.
    once: bool,
}

impl OpenStream {
    fn resubscribe_payload(&self) -> Value {
        let after = self.resume.as_ref().map_or(0, ResumeCursor::get);
        let mut payload = self.payload.clone();
        if self.sent
            && after > 0
            && let Value::Object(fields) = &mut payload
        {
            fields.insert("afterSequence".into(), after.into());
        }
        payload
    }
}

#[derive(Default)]
struct State {
    calls: HashMap<u64, oneshot::Sender<Result<Value, CallError>>>,
    streams: HashMap<u64, OpenStream>,
    /// Bumped per socket so acks for chunks from a replaced socket are dropped.
    generation: u64,
}

impl State {
    fn end_once(&mut self) {
        for (_, stream) in self.streams.extract_if(|_, stream| stream.once) {
            let _ = stream
                .items
                .send(StreamMsg::End(Err(CallError::Disconnected)));
        }
    }

    fn end_streams(&mut self, error: &CallError) {
        for (_, stream) in self.streams.drain() {
            let _ = stream.items.send(StreamMsg::End(Err(error.clone())));
        }
    }
}

enum Outcome {
    ClientGone,
    SocketLost,
}

pub(crate) async fn run(
    options: ConnectOptions,
    mut socket: Socket,
    mut ops: mpsc::UnboundedReceiver<Op>,
    status: watch::Sender<ConnectionStatus>,
) {
    let mut state = State::default();
    loop {
        let outcome = drive(&options, &mut socket, &mut ops, &mut state).await;
        for (_, reply) in state.calls.drain() {
            let _ = reply.send(Err(CallError::Disconnected));
        }
        state.end_once();
        if matches!(outcome, Outcome::ClientGone) {
            status.send_replace(ConnectionStatus::Closed);
            return;
        }
        if !options.reconnect {
            state.end_streams(&CallError::Disconnected);
            status.send_replace(ConnectionStatus::Closed);
            return;
        }
        status.send_replace(ConnectionStatus::Reconnecting);
        socket = match reconnect(&options, &mut ops, &mut state).await {
            Some(socket) => socket,
            None => {
                status.send_replace(ConnectionStatus::Closed);
                return;
            }
        };
        status.send_replace(ConnectionStatus::Connected);
        state.generation += 1;
        let mut resubscribed = true;
        for (&id, stream) in &mut state.streams {
            let request = request_message(id, &stream.method, &stream.resubscribe_payload());
            if send(&options, &mut socket, &request).await.is_err() {
                resubscribed = false;
                break;
            }
            if stream.sent {
                let _ = stream.items.send(StreamMsg::Resubscribed);
            }
            stream.sent = true;
        }
        if !resubscribed {
            // The new socket died at once; the next drive notices and reconnects again.
            continue;
        }
    }
}

/// Waits out backoff between attempts while still serving ops: calls fail fast, streams queue.
async fn reconnect(
    options: &ConnectOptions,
    ops: &mut mpsc::UnboundedReceiver<Op>,
    state: &mut State,
) -> Option<Socket> {
    for attempt in 0u32.. {
        let wait = backoff(attempt);
        let deadline = Instant::now() + wait;
        loop {
            tokio::select! {
                op = ops.recv() => match op {
                    None => return None,
                    Some(op) => queue_offline(op, state),
                },
                () = sleep_until(deadline) => break,
            }
        }
        let attempt = open_with_timeout(options);
        tokio::pin!(attempt);
        let result = loop {
            tokio::select! {
                result = &mut attempt => break result,
                op = ops.recv() => match op {
                    None => return None,
                    Some(op) => queue_offline(op, state),
                },
            }
        };
        match result {
            Ok(socket) => return Some(socket),
            Err(error) if error.is_final() => {
                let reason = match error {
                    ConnectError::Rejected { status, .. } => CallError::Refused(status),
                    _ => CallError::Disconnected,
                };
                state.end_streams(&reason);
                return None;
            }
            Err(_) => {}
        }
    }
    None
}

/// Capped exponential backoff with up to 25% jitter.
fn backoff(attempt: u32) -> Duration {
    let base = Duration::from_millis(250)
        .saturating_mul(1 << attempt.min(6))
        .min(MAX_BACKOFF);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.subsec_nanos());
    let jitter_ms = u64::from(nanos) % (base.as_millis() as u64 / 4 + 1);
    base + Duration::from_millis(jitter_ms)
}

fn queue_offline(op: Op, state: &mut State) {
    match op {
        Op::Call { reply, .. } => {
            let _ = reply.send(Err(CallError::Disconnected));
        }
        Op::Stream {
            once: true, items, ..
        } => {
            let _ = items.send(StreamMsg::End(Err(CallError::Disconnected)));
        }
        Op::Stream {
            id,
            method,
            payload,
            items,
            resume,
            once,
        } => {
            state.streams.insert(
                id,
                OpenStream {
                    method,
                    payload,
                    items,
                    sent: false,
                    resume,
                    once,
                },
            );
        }
        Op::Interrupt { id } => {
            state.streams.remove(&id);
            state.calls.remove(&id);
        }
        Op::Ack { .. } => {}
    }
}

async fn drive(
    options: &ConnectOptions,
    socket: &mut Socket,
    ops: &mut mpsc::UnboundedReceiver<Op>,
    state: &mut State,
) -> Outcome {
    let mut joiner = FramePartJoiner::default();
    let mut last_inbound = Instant::now();
    let mut last_ping = last_inbound;
    let mut first_unanswered_ping: Option<Instant> = None;
    loop {
        let quiet_since = last_inbound.max(last_ping);
        let ping_at = quiet_since + options.ping_idle;
        let deadline = first_unanswered_ping
            .map_or(ping_at, |first| ping_at.min(first + options.ping_timeout));
        tokio::select! {
            op = ops.recv() => {
                let Some(op) = op else {
                    let _ = socket.close(None).await;
                    return Outcome::ClientGone;
                };
                if send_op(options, socket, state, op).await.is_err() {
                    return Outcome::SocketLost;
                }
            }
            message = socket.next() => {
                let text = match message {
                    Some(Ok(Message::Text(text))) => text,
                    Some(Ok(Message::Close(_)) | Err(_)) | None => return Outcome::SocketLost,
                    Some(Ok(_)) => continue,
                };
                last_inbound = Instant::now();
                first_unanswered_ping = None;
                let Some(frame) = joiner.push(text.as_str()) else {
                    continue;
                };
                if let Some(tap) = &options.frame_tap {
                    tap(Direction::Received, &frame);
                }
                // One message we can't read (e.g. a tag from a newer server) must not take the
                // rest of its frame with it.
                let Ok(values) = rpc::decode_frame::<Value>(&frame) else {
                    continue;
                };
                for value in values {
                    let Ok(message) = serde_json::from_value::<ServerMessage>(value) else {
                        continue;
                    };
                    if handle(options, socket, state, message).await.is_err() {
                        return Outcome::SocketLost;
                    }
                }
            }
            () = sleep_until(deadline) => {
                let now = Instant::now();
                if first_unanswered_ping.is_some_and(|first| now >= first + options.ping_timeout) {
                    return Outcome::SocketLost;
                }
                if now >= ping_at {
                    if send(options, socket, &ClientMessage::Ping).await.is_err() {
                        return Outcome::SocketLost;
                    }
                    last_ping = now;
                    first_unanswered_ping.get_or_insert(now);
                }
            }
        }
    }
}

fn request_message(id: u64, method: &str, payload: &Value) -> ClientMessage {
    ClientMessage::Request(Request::new(id, method, payload.clone()))
}

async fn send_op(
    options: &ConnectOptions,
    socket: &mut Socket,
    state: &mut State,
    op: Op,
) -> Result<(), SocketGone> {
    match op {
        Op::Call {
            id,
            method,
            payload,
            reply,
        } => {
            let request = request_message(id, &method, &payload);
            state.calls.insert(id, reply);
            send(options, socket, &request).await
        }
        Op::Stream {
            id,
            method,
            payload,
            items,
            resume,
            once,
        } => {
            let request = request_message(id, &method, &payload);
            state.streams.insert(
                id,
                OpenStream {
                    method,
                    payload,
                    items,
                    sent: true,
                    resume,
                    once,
                },
            );
            send(options, socket, &request).await
        }
        Op::Interrupt { id } => {
            if state.streams.remove(&id).is_none() && state.calls.remove(&id).is_none() {
                return Ok(());
            }
            let interrupt = ClientMessage::Interrupt {
                request_id: RequestId::Number(id),
            };
            send(options, socket, &interrupt).await
        }
        Op::Ack { id, generation } => {
            if generation != state.generation || !state.streams.contains_key(&id) {
                return Ok(());
            }
            let ack = ClientMessage::Ack {
                request_id: RequestId::Number(id),
            };
            send(options, socket, &ack).await
        }
    }
}

async fn handle(
    options: &ConnectOptions,
    socket: &mut Socket,
    state: &mut State,
    message: ServerMessage,
) -> Result<(), SocketGone> {
    match message {
        ServerMessage::Chunk { request_id, values } => {
            // The TS server holds the next chunk until it is acked; the subscription acks once
            // its consumer takes this one. A chunk nobody wants is acked here so nothing stalls.
            if let RequestId::Number(id) = request_id
                && let Some(stream) = state.streams.get(&id)
                && stream
                    .items
                    .send(StreamMsg::Chunk {
                        values,
                        generation: state.generation,
                    })
                    .is_ok()
            {
                return Ok(());
            }
            send(options, socket, &ClientMessage::Ack { request_id }).await?;
        }
        ServerMessage::Exit { request_id, exit } => {
            let RequestId::Number(id) = request_id else {
                return Ok(());
            };
            let result = match exit {
                Exit::Success { value } => Ok(value),
                Exit::Failure { cause } => Err(CallError::from_cause(cause)),
            };
            if let Some(reply) = state.calls.remove(&id) {
                let _ = reply.send(result);
            } else if let Some(stream) = state.streams.remove(&id) {
                let _ = stream.items.send(StreamMsg::End(result.map(|_| ())));
            }
        }
        ServerMessage::Defect { defect } => {
            let error = CallError::Defect(defect);
            for (_, reply) in state.calls.drain() {
                let _ = reply.send(Err(error.clone()));
            }
            state.end_streams(&error);
        }
        ServerMessage::Pong => {}
    }
    Ok(())
}

async fn send(
    options: &ConnectOptions,
    socket: &mut Socket,
    message: &ClientMessage,
) -> Result<(), SocketGone> {
    let frame = rpc::encode_frame(message);
    if let Some(tap) = &options.frame_tap {
        tap(Direction::Sent, &frame);
    }
    socket
        .send(Message::text(frame))
        .await
        .map_err(|_| SocketGone)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_the_socket_url() {
        let url = socket_url(&Url::parse("http://127.0.0.1:3773").unwrap()).unwrap();
        assert_eq!(
            url.as_str(),
            "ws://127.0.0.1:3773/ws?orchestrationProtocol=2&clientCapabilities=settingsSecretReferences%2ChttpUsageLimitSources&frameParts=1"
        );
        let nested = socket_url(&Url::parse("https://host/base/").unwrap()).unwrap();
        assert!(nested.as_str().starts_with("wss://host/base/ws?"));
    }

    #[test]
    fn backoff_is_capped() {
        assert!(backoff(0) >= Duration::from_millis(250));
        assert!(backoff(30) <= MAX_BACKOFF + MAX_BACKOFF / 4);
    }
}
