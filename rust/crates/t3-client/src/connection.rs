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
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream};
use url::Url;

use crate::attempt::{self, ConnectError, FailureReason, Opened};
use crate::{
    CallError, ConnectOptions, ConnectionStatus, Direction, Op, ResumeCursor, Route, StreamMsg,
};

pub(crate) type Socket = WebSocketStream<MaybeTlsStream<TcpStream>>;

/// Wire shapes this client understands (`C/environment.ts:19-24`).
const CLIENT_CAPABILITIES: &str = "settingsSecretReferences,httpUsageLimitSources";
/// The first loss of a live socket retries almost at once.
const SESSION_LOSS_DELAY: Duration = Duration::from_millis(250);
const MAX_BACKOFF: Duration = Duration::from_secs(300);
/// A socket that lasted this long clears the backoff.
const STABLE_AFTER: Duration = Duration::from_secs(30);
const APPROVAL_DELAY: Duration = Duration::from_secs(4);

/// `ws(s)://host[/base]/ws?orchestrationProtocol=2&clientCapabilities=…&frameParts=1`. No
/// `ackWindow`, so the server expects one Ack per chunk. The protocol is left out for a server that
/// is to be updated: naming one makes it refuse the socket.
pub(crate) fn socket_url(base: &Url, any_protocol: bool) -> Result<Url, ConnectError> {
    let mut url = base.clone();
    let invalid = || ConnectError::new(FailureReason::Configuration, "Backend URL is invalid.");
    let scheme = match url.scheme() {
        "http" | "ws" => "ws",
        "https" | "wss" => "wss",
        _ => return Err(invalid()),
    };
    url.set_scheme(scheme).map_err(|()| invalid())?;
    let path = format!("{}{WEBSOCKET_PATH}", url.path().trim_end_matches('/'));
    url.set_path(&path);
    url.set_fragment(None);
    url.set_query(None);
    if !any_protocol {
        let version = ORCHESTRATION_PROTOCOL_VERSION.to_string();
        url.query_pairs_mut()
            .append_pair("orchestrationProtocol", &version);
    }
    url.query_pairs_mut()
        .append_pair("clientCapabilities", CLIENT_CAPABILITIES)
        .append_pair("frameParts", "1");
    Ok(url)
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
    /// The machine's addresses changed: connect again, by the first that answers.
    Rerouted,
}

/// Owns the connection for the client's whole life: it is the only place that retries.
pub(crate) async fn run(
    mut options: ConnectOptions,
    mut opened: Option<Opened>,
    mut ops: mpsc::UnboundedReceiver<Op>,
    status: watch::Sender<ConnectionStatus>,
) {
    let mut state = State::default();
    let mut ladder = Ladder::default();
    loop {
        let current = match opened.take() {
            Some(opened) => opened,
            None => match reconnect(&mut options, &mut ops, &mut state, &mut ladder, &status).await
            {
                Some(opened) => opened,
                None => break,
            },
        };
        let mut socket = current.socket;
        let since = Instant::now();
        ladder.failure = None;
        status.send_replace(ConnectionStatus::Connected {
            route: current.route,
            refused: current.refused,
        });
        state.generation += 1;
        let outcome = if resubscribe(&options, &mut socket, &mut state)
            .await
            .is_err()
        {
            Outcome::SocketLost
        } else {
            drive(&mut options, &mut socket, &mut ops, &mut state).await
        };
        for (_, reply) in state.calls.drain() {
            let _ = reply.send(Err(CallError::Disconnected));
        }
        state.end_once();
        if matches!(outcome, Outcome::ClientGone) {
            break;
        }
        if !options.reconnect {
            state.end_streams(&CallError::Disconnected);
            break;
        }
        if since.elapsed() >= STABLE_AFTER || matches!(outcome, Outcome::Rerouted) {
            ladder = Ladder::default();
        }
        if matches!(outcome, Outcome::SocketLost) {
            ladder.lost();
        }
    }
    status.send_replace(ConnectionStatus::Closed);
}

async fn resubscribe(
    options: &ConnectOptions,
    socket: &mut Socket,
    state: &mut State,
) -> Result<(), SocketGone> {
    for (&id, stream) in &mut state.streams {
        let request = request_message(id, &stream.method, &stream.resubscribe_payload());
        send(options, socket, &request).await?;
        if stream.sent {
            let _ = stream.items.send(StreamMsg::Resubscribed);
        }
        stream.sent = true;
    }
    Ok(())
}

/// The retry schedule (`retryDelayMs` in `connection/supervisor.ts`): a doubling ceiling with the
/// delay in its upper half.
#[derive(Default)]
struct Ladder {
    failures: u32,
    delay: Duration,
    failure: Option<ConnectError>,
}

impl Ladder {
    /// A live socket was lost. That is not a failed attempt, so no reason is shown yet.
    fn lost(&mut self) {
        self.delay = if self.failures == 0 {
            SESSION_LOSS_DELAY.mul_f64(0.5 + jitter() / 2.0)
        } else {
            retry_delay(self.failures)
        };
        self.failures += 1;
    }

    fn failed(&mut self, error: ConnectError) {
        self.delay = if error.reason == FailureReason::ApprovalPending {
            APPROVAL_DELAY
        } else {
            retry_delay(self.failures)
        };
        self.failures += 1;
        self.failure = Some(error);
    }
}

fn retry_delay(failures: u32) -> Duration {
    let ceiling = Duration::from_secs(1 << (failures + 1).min(9)).min(MAX_BACKOFF);
    ceiling.mul_f64(0.5 + jitter() / 2.0)
}

fn jitter() -> f64 {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.subsec_nanos());
    f64::from(nanos % 1_000) / 1_000.0
}

/// Retries until a socket opens, serving ops meanwhile: calls fail fast, streams queue. A failure
/// only the user can fix waits for a retry or new routes.
async fn reconnect(
    options: &mut ConnectOptions,
    ops: &mut mpsc::UnboundedReceiver<Op>,
    state: &mut State,
    ladder: &mut Ladder,
    status: &watch::Sender<ConnectionStatus>,
) -> Option<Opened> {
    loop {
        if !ladder.delay.is_zero() {
            let blocked = ladder.failure.as_ref().filter(|error| error.is_blocked());
            status.send_replace(match blocked {
                Some(error) => ConnectionStatus::Blocked(error.clone()),
                None => ConnectionStatus::Reconnecting {
                    attempt: ladder.failures,
                    retry_at: Some(std::time::SystemTime::now() + ladder.delay),
                    failure: ladder.failure.clone(),
                },
            });
            let is_blocked = blocked.is_some();
            let deadline = Instant::now() + ladder.delay;
            loop {
                tokio::select! {
                    op = ops.recv() => if offline_op(op?, options, state) {
                        *ladder = Ladder::default();
                        break;
                    },
                    () = sleep_until(deadline), if !is_blocked => break,
                }
            }
        }
        status.send_replace(if ladder.failures == 0 {
            ConnectionStatus::Connecting
        } else {
            ConnectionStatus::Reconnecting {
                attempt: ladder.failures + 1,
                retry_at: None,
                failure: ladder.failure.clone(),
            }
        });
        let result = {
            let current = options.clone();
            let attempt = attempt::connect(&current);
            tokio::pin!(attempt);
            loop {
                tokio::select! {
                    result = &mut attempt => break Some(result),
                    op = ops.recv() => if offline_op(op?, options, state) {
                        break None;
                    },
                }
            }
        };
        match result {
            Some(Ok(opened)) => return Some(opened),
            Some(Err(error)) => ladder.failed(error),
            None => *ladder = Ladder::default(),
        }
    }
}

/// Whether the op asks to try again right now.
fn offline_op(op: Op, options: &mut ConnectOptions, state: &mut State) -> bool {
    match op {
        Op::Retry => true,
        Op::Routes {
            routes,
            environment_id,
        } => {
            let changed = options.routes != routes;
            options.routes = routes;
            options.environment_id = environment_id;
            changed
        }
        op => {
            queue_offline(op, state);
            false
        }
    }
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
        Op::Ack { .. } | Op::Retry | Op::Routes { .. } => {}
    }
}

async fn drive(
    options: &mut ConnectOptions,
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
                if let Op::Routes { routes, environment_id } = op {
                    let addresses = |routes: &[Route]| -> Vec<_> {
                        routes.iter().map(|route| route.base_url.clone()).collect()
                    };
                    let moved = addresses(&routes) != addresses(&options.routes);
                    options.routes = routes;
                    options.environment_id = environment_id;
                    if moved {
                        let _ = socket.close(None).await;
                        return Outcome::Rerouted;
                    }
                    // A renewed token serves the next attempt.
                    continue;
                }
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
        Op::Retry | Op::Routes { .. } => Ok(()),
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
        let url = socket_url(&Url::parse("http://127.0.0.1:3773").unwrap(), false).unwrap();
        assert_eq!(
            url.as_str(),
            "ws://127.0.0.1:3773/ws?orchestrationProtocol=2&clientCapabilities=settingsSecretReferences%2ChttpUsageLimitSources&frameParts=1"
        );
        let nested = socket_url(&Url::parse("https://host/base/").unwrap(), false).unwrap();
        assert!(nested.as_str().starts_with("wss://host/base/ws?"));
        let older = socket_url(&Url::parse("http://host").unwrap(), true).unwrap();
        assert!(!older.as_str().contains("orchestrationProtocol"));
    }

    #[test]
    fn the_retry_delay_doubles_up_to_five_minutes() {
        for (failures, ceiling) in [(0, 2), (1, 4), (7, 256), (8, 300), (40, 300)] {
            let delay = retry_delay(failures).as_secs_f64();
            assert!(delay >= f64::from(ceiling) / 2.0 && delay <= f64::from(ceiling));
        }
    }
}
