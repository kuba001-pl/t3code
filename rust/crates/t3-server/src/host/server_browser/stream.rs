//! `/api/preview-stream`: a tab's live picture and input over a WebSocket, its downloads, and
//! files for its pickers (`ServerBrowserStream.ts`, `PreviewFrameWindow.ts`).

use std::collections::{HashMap, VecDeque};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::task::Poll;
use std::time::{Duration, Instant};

use axum::Router;
use axum::body::Bytes;
use axum::extract::ws::rejection::WebSocketUpgradeRejection;
use axum::extract::ws::{CloseFrame, Message, WebSocket, WebSocketUpgrade};
use axum::extract::{Query, Request, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse as _, Response};
use axum::routing::any;
use futures_util::{SinkExt as _, StreamExt as _};
use serde_json::{Value, json};
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};

use super::failure::Failure;
use super::viewer::{Frame, Hold, Output, Viewer, Watch};
use crate::SharedState;
use crate::browser::{FilePayload, Size};

const READ: &str = "orchestration:read";
const OPERATE: &str = "preview:operate";

const TAB_GONE: u16 = 4404;
const RECONNECT: u16 = 1012;
const HOST_SETUP: u16 = 4503;
const UNAVAILABLE: u16 = 4500;
/// A close reason longer than this cannot be sent.
const MAX_REASON_BYTES: usize = 123;
const CLOSE_GRACE: Duration = Duration::from_secs(1);

const MAX_FRAME: Size = Size {
    width: 7680,
    height: 4320,
};
const MAX_BUFFER_BYTES: usize = 8 * 1024 * 1024;

const UPLOAD_MAX_BYTES: usize = 100 * 1024 * 1024;
const UPLOAD_MAX_FILES: usize = 20;
/// What the parts' own headers may add to the files.
const UPLOAD_OVERHEAD_BYTES: usize = 1024 * 1024;

type Params = HashMap<String, String>;

pub fn routes() -> Router<SharedState> {
    Router::new()
        .route("/api/preview-stream", any(no_route).get(not_found))
        .route("/api/preview-stream/ws", any(no_route).get(watch))
        .route("/api/preview-stream/download", any(no_route).get(download))
        .route(
            "/api/preview-stream/upload",
            any(no_route)
                .get(|| async { plain(StatusCode::METHOD_NOT_ALLOWED, "Method Not Allowed") })
                .post(upload)
                .layer(axum::extract::DefaultBodyLimit::disable()),
        )
        .route("/api/preview-stream/{*rest}", any(no_route).get(not_found))
}

fn plain(status: StatusCode, text: &'static str) -> Response {
    (status, [(header::CONTENT_TYPE, "text/plain")], text).into_response()
}

async fn not_found() -> Response {
    plain(StatusCode::NOT_FOUND, "Not Found")
}

async fn no_route() -> StatusCode {
    StatusCode::NOT_FOUND
}

fn whole(value: Option<f64>, fallback: u32, max: u32) -> u32 {
    match value {
        Some(value) if value.is_finite() && value > 0.0 => value.round().min(f64::from(max)) as u32,
        _ => fallback,
    }
}

fn param<'a>(params: &'a Params, key: &str) -> &'a str {
    params.get(key).map(String::as_str).unwrap_or_default()
}

/// Lets go of a viewer whichever way its connection ends.
struct Watching(Arc<Viewer>);

impl Drop for Watching {
    fn drop(&mut self) {
        let viewer = self.0.clone();
        tokio::spawn(async move { viewer.detach().await });
    }
}

enum Opening {
    Watching(Watching),
    /// Nothing to watch: what to say first, then the close code and reason.
    Refused(Option<Value>, u16, String),
}

fn host_setup(need: &str, command: &str) -> Opening {
    let reason = |command: &str| json!({"need": need, "command": command}).to_string();
    let mut told = reason(command);
    if told.len() > MAX_REASON_BYTES {
        told = reason("sudo npx t3 browser setup");
    }
    let message = json!({"type": "hostSetup", "need": need, "command": command});
    Opening::Refused(Some(message), HOST_SETUP, told)
}

fn unavailable(message: String) -> Opening {
    let told = json!({"type": "unavailable", "message": message});
    let reason = if message.len() <= MAX_REASON_BYTES {
        message
    } else {
        "T3's headless browser is not available.".into()
    };
    Opening::Refused(Some(told), UNAVAILABLE, reason)
}

async fn watch(
    State(state): State<SharedState>,
    Query(params): Query<Params>,
    headers: HeaderMap,
    upgrade: Result<WebSocketUpgrade, WebSocketUpgradeRejection>,
) -> Response {
    let Ok(upgrade) = upgrade else {
        return not_found().await;
    };
    let session = match crate::http::authenticate_media(&state, &headers, &params, READ).await {
        Ok(session) => session,
        Err(response) => return response,
    };
    let (thread, tab) = (param(&params, "threadId"), param(&params, "tabId"));
    if thread.is_empty() || tab.is_empty() {
        return not_found().await;
    }
    let number = |key: &str, fallback, max| {
        whole(
            params
                .get(key)
                .and_then(|value| value.trim().parse::<f64>().ok()),
            fallback,
            max,
        )
    };
    let can_operate = session.has_scope(OPERATE) && param(&params, "interactive") != "false";
    let paused = param(&params, "paused") == "true";
    let wanted = Watch {
        can_operate,
        max: Size {
            width: number("maxWidth", 1280, MAX_FRAME.width),
            height: number("maxHeight", 800, MAX_FRAME.height),
        },
        quality: number("quality", 70, 100),
        paused,
    };
    let browser = state.host.browser.clone();
    let (thread, tab) = (thread.to_owned(), tab.to_owned());
    // On a task of its own: a client that leaves meanwhile must not leave a viewer behind.
    let attaching = tokio::spawn(async move {
        browser
            .attach_viewer(&thread, &tab, wanted)
            .await
            .map(Watching)
    });
    let opening = match attaching.await {
        Ok(Ok(watching)) => Opening::Watching(watching),
        Ok(Err(Failure::TabNotFound)) => Opening::Refused(None, TAB_GONE, "tab closed".into()),
        Ok(Err(Failure::Launch(cause))) => match *cause {
            Failure::HostSetup { need, command, .. } => host_setup(need, &command),
            Failure::Unavailable(message) => unavailable(message),
            other => {
                eprintln!(
                    "t3-server: server preview browser failed to start: {}",
                    other.message()
                );
                return plain(StatusCode::SERVICE_UNAVAILABLE, "Service Unavailable");
            }
        },
        _ => return StatusCode::NO_CONTENT.into_response(),
    };
    upgrade.on_upgrade(async move |socket| match opening {
        Opening::Refused(message, code, reason) => refuse(socket, message, code, reason).await,
        Opening::Watching(watching) => {
            tokio::select! {
                () = serve(socket, &watching.0, can_operate, paused) => {}
                () = crate::http::session_ended(state, session) => {}
            }
        }
    })
}

fn closing(code: u16, reason: String) -> Message {
    Message::Close(Some(CloseFrame {
        code,
        reason: reason.into(),
    }))
}

async fn refuse(mut socket: WebSocket, message: Option<Value>, code: u16, reason: String) {
    if let Some(message) = message {
        let _ = socket.send(Message::Text(message.to_string().into())).await;
    }
    let _ = socket.send(closing(code, reason)).await;
    let drained = async { while let Some(Ok(_)) = socket.recv().await {} };
    let _ = tokio::time::timeout(CLOSE_GRACE, drained).await;
}

const MAX_IN_FLIGHT: usize = 6;
const STALE_AFTER: Duration = Duration::from_secs(2);
const FRAME_INTERVAL: Duration = Duration::from_millis(33);
const FRAMES_TO_SWITCH: u32 = 2;

/// Whether a viewer's link is fast: it carries a frame in less time than frames arrive, so
/// several can be unacked without one waiting behind another. An empty message sent ahead of a
/// frame on an idle link returns in the link's latency; what the frame takes beyond that is its
/// transfer time. Any other link gets one frame at a time.
#[derive(Default)]
struct FrameWindow {
    last_ack: Option<Instant>,
    latency: Option<Duration>,
    fast: bool,
    contrary: u32,
    /// When each unacked message left, and whether it was the empty one.
    in_flight: VecDeque<(Instant, bool)>,
}

impl FrameWindow {
    fn forget_stale(&mut self, now: Instant) {
        if self
            .last_ack
            .is_some_and(|last| now.saturating_duration_since(last) <= STALE_AFTER)
        {
            return;
        }
        self.latency = None;
        self.fast = false;
        self.contrary = 0;
    }

    fn can_send(&mut self, now: Instant) -> bool {
        self.forget_stale(now);
        let frames = self.in_flight.iter().filter(|(_, probe)| !probe).count();
        self.in_flight.is_empty() || (self.fast && frames < MAX_IN_FLIGHT)
    }

    /// Whether the viewer's ack answers a frame.
    fn acked(&mut self, now: Instant) -> bool {
        let Some((sent, probe)) = self.in_flight.pop_front() else {
            return false;
        };
        self.forget_stale(now);
        self.last_ack = Some(now);
        let round_trip = now.saturating_duration_since(sent);
        if probe {
            self.latency = Some(round_trip);
            return false;
        }
        let Some(latency) = self.latency else {
            return true;
        };
        // One frame does not decide: a late ack is not a slow link, and an empty message whose
        // ack was held up until its image arrived makes a slow link look fast.
        if (round_trip.saturating_sub(latency) <= FRAME_INTERVAL) == self.fast {
            self.contrary = 0;
        } else {
            self.contrary += 1;
            if self.contrary >= FRAMES_TO_SWITCH {
                self.fast = !self.fast;
                self.contrary = 0;
            }
        }
        true
    }
}

struct Image(Arc<Vec<u8>>);

impl AsRef<[u8]> for Image {
    fn as_ref(&self) -> &[u8] {
        &self.0
    }
}

/// What waits for the socket, by size: a viewer that stops reading is cut off.
struct Outbox {
    messages: UnboundedSender<Message>,
    waiting: Arc<AtomicUsize>,
}

fn size_of(message: &Message) -> usize {
    14 + match message {
        Message::Text(text) => text.len(),
        Message::Binary(bytes) => bytes.len(),
        _ => 0,
    }
}

impl Outbox {
    /// Fails when the viewer is too far behind.
    fn send(&self, messages: impl IntoIterator<Item = Message>) -> Result<(), ()> {
        for message in messages {
            let size = size_of(&message);
            if self.waiting.fetch_add(size, Ordering::Relaxed) + size > MAX_BUFFER_BYTES {
                return Err(());
            }
            self.messages.send(message).map_err(|_| ())?;
        }
        Ok(())
    }
}

async fn write_out(
    mut sink: futures_util::stream::SplitSink<WebSocket, Message>,
    mut messages: UnboundedReceiver<Message>,
    waiting: Arc<AtomicUsize>,
) {
    while let Some(message) = messages.recv().await {
        let (size, last) = (size_of(&message), matches!(message, Message::Close(_)));
        if sink.send(message).await.is_err() || last {
            break;
        }
        waiting.fetch_sub(size, Ordering::Relaxed);
    }
}

/// Starts work now, so what it queues keeps the order of the messages, and lets it finish alone:
/// dialog replies and takeovers must reach an action already waiting on the page.
async fn begin(work: impl Future<Output = ()> + Send + 'static) {
    let mut work = Box::pin(work);
    let begun = std::future::poll_fn(|context| Poll::Ready(work.as_mut().poll(context))).await;
    if begun.is_pending() {
        tokio::spawn(work);
    }
}

struct Link {
    outbox: Outbox,
    window: FrameWindow,
    paused: bool,
    /// The newest frame, while the link is busy.
    pending: Option<Frame>,
    /// Chromium's claim on each unacked frame, or none once it was let go.
    held: VecDeque<Option<Hold>>,
}

impl Link {
    fn send_frame(&mut self, frame: Frame, now: Instant) -> Result<(), ()> {
        // Viewers ack every binary message and cannot decode an empty one, so it paints nothing
        // and its ack times the link without an image on it.
        let probing = self.window.in_flight.is_empty();
        if probing {
            self.window.in_flight.push_back((now, true));
        }
        self.window.in_flight.push_back((now, false));
        // On a fast link Chromium is let go at once: waiting for the viewer would cap capture at
        // the frames Chromium leaves unacked per round trip.
        self.held
            .push_back(if self.window.fast { None } else { frame.hold });
        let image = Message::Binary(Bytes::from_owner(Image(frame.data)));
        self.outbox.send(
            probing
                .then(|| Message::Binary(Bytes::new()))
                .into_iter()
                .chain([image]),
        )
    }

    /// Fails once there is nothing more to send.
    fn output(&mut self, output: Output) -> Result<(), ()> {
        let now = Instant::now();
        match output {
            Output::Frame(_) if self.paused => Ok(()),
            Output::Frame(frame) => {
                if self.window.can_send(now) {
                    self.pending = None;
                    self.send_frame(frame, now)
                } else {
                    self.pending = Some(frame);
                    Ok(())
                }
            }
            Output::Message(message) => self
                .outbox
                .send([Message::Text(message.to_string().into())]),
            Output::Gone => {
                let _ = self.outbox.send([closing(TAB_GONE, "tab closed".into())]);
                Err(())
            }
            Output::Reconnect => {
                let _ = self.outbox.send([closing(RECONNECT, "reconnect".into())]);
                Err(())
            }
        }
    }

    async fn receive(
        &mut self,
        viewer: &Arc<Viewer>,
        can_operate: bool,
        message: Value,
    ) -> Result<(), ()> {
        match message["type"].as_str() {
            Some(kind @ ("pause" | "resume")) => {
                self.paused = kind == "pause";
                if self.paused {
                    self.pending = None;
                }
                let (viewer, paused) = (viewer.clone(), self.paused);
                begin(async move { viewer.set_paused(paused).await }).await;
            }
            Some("frameCap")
                if message.get("maxWidth").is_some() && message.get("maxHeight").is_some() =>
            {
                let side = |key: &str, max| {
                    let value = &message[key];
                    let text = value.as_str().and_then(|text| text.trim().parse().ok());
                    whole(value.as_f64().or(text), 0, max)
                };
                let max = Size {
                    width: side("maxWidth", MAX_FRAME.width),
                    height: side("maxHeight", MAX_FRAME.height),
                };
                if max.width > 0 && max.height > 0 {
                    let viewer = viewer.clone();
                    begin(async move { viewer.set_frame_cap(max).await }).await;
                }
            }
            Some("ack") => {
                let now = Instant::now();
                if self.window.acked(now) {
                    self.held.pop_front();
                }
                if !self.paused
                    && self.pending.is_some()
                    && self.window.can_send(now)
                    && let Some(frame) = self.pending.take()
                {
                    return self.send_frame(frame, now);
                }
            }
            _ if can_operate => {
                let viewer = viewer.clone();
                begin(async move { viewer.input(message).await }).await;
            }
            _ => {}
        }
        Ok(())
    }
}

async fn serve(socket: WebSocket, viewer: &Arc<Viewer>, can_operate: bool, paused: bool) {
    let (sink, mut source) = socket.split();
    let (messages, queued) = unbounded_channel();
    let waiting = Arc::new(AtomicUsize::new(0));
    let mut writing = tokio::spawn(write_out(sink, queued, waiting.clone()));
    let mut link = Link {
        outbox: Outbox { messages, waiting },
        window: FrameWindow::default(),
        paused,
        pending: None,
        held: VecDeque::new(),
    };
    // Clients that older servers never told this keep reconnecting to change the cap.
    let greeting = Message::Text(json!({"type": "frameCapSupported"}).to_string().into());
    let mut open = link.outbox.send([greeting]);
    let mut ending = false;
    while open.is_ok() {
        open = tokio::select! {
            output = viewer.next() => {
                ending = matches!(output, Output::Gone | Output::Reconnect);
                link.output(output)
            }
            received = source.next() => {
                let message = match received {
                    Some(Ok(Message::Text(text))) => serde_json::from_str(&text),
                    Some(Ok(Message::Binary(bytes))) => serde_json::from_slice(&bytes),
                    Some(Ok(Message::Ping(_) | Message::Pong(_))) => continue,
                    _ => break,
                };
                link.receive(viewer, can_operate, message.unwrap_or_default()).await
            }
            _ = &mut writing => break,
        };
    }
    if ending {
        let drained = async {
            let _ = (&mut writing).await;
            while let Some(Ok(_)) = source.next().await {}
        };
        let _ = tokio::time::timeout(CLOSE_GRACE, drained).await;
    }
    writing.abort();
}

async fn download(
    State(state): State<SharedState>,
    Query(params): Query<Params>,
    headers: HeaderMap,
) -> Response {
    if let Err(response) = crate::http::authenticate_media(&state, &headers, &params, READ).await {
        return response;
    }
    let browser = &state.host.browser;
    let saved = browser.download(
        param(&params, "threadId"),
        param(&params, "tabId"),
        param(&params, "id"),
    );
    let Some((path, name)) = saved else {
        return not_found().await;
    };
    crate::host::assets::serve::file_download(&path, &name)
        .await
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

async fn upload(
    State(state): State<SharedState>,
    Query(params): Query<Params>,
    request: Request,
) -> Response {
    let headers = request.headers();
    if let Err(response) = crate::http::authenticate_media(&state, headers, &params, OPERATE).await
    {
        return response;
    }
    let boundary = headers
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .filter(|kind| kind.to_ascii_lowercase().starts_with("multipart/form-data"))
        .and_then(crate::guest::http::multipart_boundary);
    let Some(boundary) = boundary else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    let limit = UPLOAD_MAX_BYTES + UPLOAD_OVERHEAD_BYTES;
    let Ok(body) = axum::body::to_bytes(request.into_body(), limit).await else {
        return StatusCode::PAYLOAD_TOO_LARGE.into_response();
    };
    let parts =
        tokio::task::spawn_blocking(move || crate::guest::http::parse_multipart(&body, &boundary));
    let Some(parts) = parts.await.ok().flatten() else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    let total: usize = parts.iter().map(|part| part.body.len()).sum();
    if parts.len() > UPLOAD_MAX_FILES || total > UPLOAD_MAX_BYTES {
        return StatusCode::PAYLOAD_TOO_LARGE.into_response();
    }
    let files: Vec<FilePayload> = parts
        .into_iter()
        .filter_map(|part| {
            Some(FilePayload {
                name: part.filename?,
                mime_type: part
                    .content_type
                    .unwrap_or_else(|| "application/octet-stream".into()),
                bytes: part.body,
            })
        })
        .collect();
    let answered = state
        .host
        .browser
        .answer_chooser(
            param(&params, "threadId"),
            param(&params, "tabId"),
            param(&params, "chooser"),
            &files,
        )
        .await;
    if answered {
        StatusCode::NO_CONTENT.into_response()
    } else {
        plain(
            StatusCode::CONFLICT,
            "The page's file picker is no longer open.",
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_link_measured_fast_carries_several_frames() {
        let ms = Duration::from_millis;
        let start = Instant::now();
        let mut window = FrameWindow::default();
        let mut now = start;
        for _ in 0..2 {
            assert!(window.can_send(now));
            window.in_flight.extend([(now, true), (now, false)]);
            assert!(!window.can_send(now));
            assert!(!window.acked(now + ms(50)));
            assert!(window.acked(now + ms(60)));
            now += ms(100);
        }
        assert!(window.fast);
        for _ in 0..MAX_IN_FLIGHT {
            assert!(window.can_send(now));
            window.in_flight.push_back((now, false));
        }
        assert!(!window.can_send(now));
        // An idle spell says nothing about the link any more.
        window.in_flight.clear();
        assert!(window.can_send(now + STALE_AFTER * 2));
        assert!(!window.fast);
    }
}
