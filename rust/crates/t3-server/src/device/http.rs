//! `/api/device-hub/*`: the subset of expo-device-hub's serve-sim API the web Device panel (and the
//! desktop panel) uses, served from `t3-devices` for every platform:
//!
//! - `GET vendor/serve-sim/helper/<device>/stream.avcc`: the AVCC record stream
//!   (`[u32 BE length][u8 tag][payload]`) carrying each new screen as a JPEG "seed" record
//!   (tag 4), which `stream.ts` paints without a video decoder. A 5-byte record with an unknown
//!   tag keeps a still screen's stream from timing out.
//! - `GET vendor/serve-sim/helper/ws?device=`: input. Client tags 0x03 touch, 0x04 button,
//!   0x06 HID key; the server sends 0x82 screen config, then 0x83 input admitted.
//! - `GET vendor/serve-sim/helper/<device>/stream.mjpeg`: the same screens as MJPEG
//!   (`multipart/x-mixed-replace`), for a browser without WebCodecs.
//! - `GET vendor/serve-emu/ws?device=`: Android video (H.264 in SEMU packets) and input
//!   ([`super::emu`]); `video=0` carries input only.
//! - `GET|POST vendor/serve-{sim,emu}/api/screenshot?device=`: a PNG.
//!
//! Auth is the session cookie or bearer, or a `wsTicket` minted for `media`.

use std::collections::HashMap;
use std::time::Duration;

use tokio::sync::watch;

use axum::Router;
use axum::body::{Body, Bytes};
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use t3_devices::Button;

use super::input::{Gesture, Phase};
use super::{DeviceError, HUB_BASE_PATH};
use crate::SharedState;
use crate::auth::{CredentialFailure, MCP_CLIENT_SUBJECT, Session};

const READ: &str = "orchestration:read";
const OPERATE: &str = "orchestration:operate";
const KEEPALIVE: Duration = Duration::from_secs(5);
/// How often an input socket looks for a live view to follow rotations by, while none runs.
const RELOOK: Duration = Duration::from_secs(2);

const TAG_SEED: u8 = 4;
const TAG_TOUCH: u8 = 0x03;
const TAG_BUTTON: u8 = 0x04;
const TAG_KEY: u8 = 0x06;
const TAG_SCREEN_CONFIG: u8 = 0x82;
const TAG_INPUT_ADMITTED: u8 = 0x83;

pub fn routes() -> Router<SharedState> {
    let base = HUB_BASE_PATH;
    Router::new()
        .route(
            &format!("{base}/vendor/serve-sim/helper/ws"),
            get(input_socket),
        )
        .route(
            &format!("{base}/vendor/serve-sim/helper/{{device}}/stream.avcc"),
            get(avcc_stream),
        )
        .route(
            &format!("{base}/vendor/serve-sim/helper/{{device}}/stream.mjpeg"),
            get(mjpeg_stream),
        )
        .route(&format!("{base}/vendor/serve-emu/ws"), get(emu_socket))
        .route(
            &format!("{base}/vendor/{{vendor}}/api/screenshot"),
            get(screenshot).post(screenshot),
        )
}

async fn authenticate(
    state: &SharedState,
    headers: &HeaderMap,
    query: &HashMap<String, String>,
    scope: &str,
) -> Result<Session, Response> {
    let ticket = query
        .get("wsTicket")
        .map(|t| t.trim().to_owned())
        .filter(|t| !t.is_empty());
    let (inner, headers) = (state.clone(), headers.clone());
    let session = state
        .read(move |connection| {
            Ok(match ticket {
                // `authenticate` refuses MCP and peer-link sessions; a ticket minted for one is
                // refused the same way.
                Some(ticket) => inner
                    .auth
                    .verify_ticket_for(connection, &ticket, "media")
                    .and_then(|session| {
                        if session.subject == MCP_CLIENT_SUBJECT {
                            Err(CredentialFailure::Invalid)
                        } else {
                            Ok(session)
                        }
                    }),
                None => inner.auth.authenticate(connection, &headers),
            })
        })
        .await
        .unwrap_or(Err(CredentialFailure::Invalid))
        .map_err(crate::http::auth_failure)?;
    if !session.has_scope(scope) {
        return Err((
            StatusCode::FORBIDDEN,
            axum::Json(json!({
                "_tag": "EnvironmentAuthorizationError",
                "message": format!("The authenticated token is missing required scope: {scope}."),
                "requiredPermission": scope,
            })),
        )
            .into_response());
    }
    Ok(session)
}

fn device_error(error: &DeviceError) -> Response {
    let status = match error {
        DeviceError::NotFound(_) => StatusCode::NOT_FOUND,
        _ => StatusCode::BAD_GATEWAY,
    };
    (
        status,
        axum::Json(json!({"error": error.message(), "detail": error.wire()})),
    )
        .into_response()
}

fn avcc_record(tag: u8, payload: &[u8]) -> Bytes {
    let mut out = Vec::with_capacity(5 + payload.len());
    out.extend_from_slice(&(payload.len() as u32 + 1).to_be_bytes());
    out.push(tag);
    out.extend_from_slice(payload);
    Bytes::from(out)
}

async fn avcc_stream(
    State(state): State<SharedState>,
    Path(device): Path<String>,
    Query(query): Query<HashMap<String, String>>,
    headers: HeaderMap,
) -> Response {
    if let Err(response) = authenticate(&state, &headers, &query, READ).await {
        return response;
    }
    let hub = match state.devices.watch(&device).await {
        Ok(hub) => hub,
        Err(error) => return device_error(&error),
    };
    let mut frames = hub.state();
    let body = async_stream(move |tx| async move {
        // The hub lives as long as this body: dropping the response stops the source.
        let _hub = hub;
        let mut sent: Option<std::sync::Arc<super::LiveFrame>> = None;
        loop {
            let current = frames.borrow_and_update().clone();
            if let Some(frame) = &current.frame
                && !sent
                    .as_ref()
                    .is_some_and(|s| std::sync::Arc::ptr_eq(s, frame))
            {
                sent = Some(frame.clone());
                if tx.send(avcc_record(TAG_SEED, &frame.jpeg)).await.is_err() {
                    return;
                }
            } else if current.error.is_some() {
                return;
            }
            match tokio::time::timeout(KEEPALIVE, frames.changed()).await {
                Ok(Ok(())) => {}
                Ok(Err(_)) => return,
                Err(_) => {
                    if tx.send(avcc_record(0, &[])).await.is_err() {
                        return;
                    }
                }
            }
        }
    });
    Response::builder()
        .header(header::CONTENT_TYPE, "application/octet-stream")
        .header(header::CACHE_CONTROL, "no-store")
        .body(body)
        .expect("stream response")
}

/// `multipart/x-mixed-replace` JPEGs, one part per new screen.
async fn mjpeg_stream(
    State(state): State<SharedState>,
    Path(device): Path<String>,
    Query(query): Query<HashMap<String, String>>,
    headers: HeaderMap,
) -> Response {
    if let Err(response) = authenticate(&state, &headers, &query, READ).await {
        return response;
    }
    let hub = match state.devices.watch(&device).await {
        Ok(hub) => hub,
        Err(error) => return device_error(&error),
    };
    let mut frames = hub.state();
    let body = async_stream(move |tx| async move {
        let _hub = hub;
        let mut sent: Option<std::sync::Arc<super::LiveFrame>> = None;
        loop {
            let current = frames.borrow_and_update().clone();
            if let Some(frame) = &current.frame
                && !sent
                    .as_ref()
                    .is_some_and(|s| std::sync::Arc::ptr_eq(s, frame))
            {
                sent = Some(frame.clone());
                if tx.send(mjpeg_part(&frame.jpeg)).await.is_err() {
                    return;
                }
            } else if current.error.is_some() {
                return;
            }
            if frames.changed().await.is_err() {
                return;
            }
        }
    });
    Response::builder()
        .header(
            header::CONTENT_TYPE,
            format!("multipart/x-mixed-replace; boundary={MJPEG_BOUNDARY}"),
        )
        .header(header::CACHE_CONTROL, "no-store")
        .body(body)
        .expect("stream response")
}

const MJPEG_BOUNDARY: &str = "t3frame";

fn mjpeg_part(jpeg: &[u8]) -> Bytes {
    let head = format!(
        "--{MJPEG_BOUNDARY}\r\nContent-Type: image/jpeg\r\nContent-Length: {}\r\n\r\n",
        jpeg.len()
    );
    let mut out = Vec::with_capacity(head.len() + jpeg.len() + 2);
    out.extend_from_slice(head.as_bytes());
    out.extend_from_slice(jpeg);
    out.extend_from_slice(b"\r\n");
    Bytes::from(out)
}

/// `connectAndroid`'s socket. Watching needs read access; input also needs operate access.
async fn emu_socket(
    State(state): State<SharedState>,
    Query(query): Query<HashMap<String, String>>,
    headers: HeaderMap,
    upgrade: WebSocketUpgrade,
) -> Response {
    let session = match authenticate(&state, &headers, &query, READ).await {
        Ok(session) => session,
        Err(response) => return response,
    };
    let Some(device) = query.get("device").cloned() else {
        return (StatusCode::BAD_REQUEST, "device is required").into_response();
    };
    let video = query.get("video").map(String::as_str) != Some("0");
    let hub = match state.devices.watch(&device).await {
        Ok(hub) => hub,
        Err(error) => return device_error(&error),
    };
    let input = if session.has_scope(OPERATE) {
        match state.devices.input(&device).await {
            Ok(queue) => Some(queue),
            Err(error) => return device_error(&error),
        }
    } else {
        None
    };
    upgrade.on_upgrade(move |socket| super::emu::serve(socket, hub, input, video))
}

/// A body fed by `produce` through a small channel; the producer stops when the client goes.
fn async_stream<F, Fut>(produce: F) -> Body
where
    F: FnOnce(tokio::sync::mpsc::Sender<Bytes>) -> Fut,
    Fut: Future<Output = ()> + Send + 'static,
{
    let (tx, rx) = tokio::sync::mpsc::channel::<Bytes>(2);
    tokio::spawn(produce(tx));
    let stream = futures_util::stream::unfold(rx, |mut rx| async move {
        rx.recv()
            .await
            .map(|bytes| (Ok::<_, std::io::Error>(bytes), rx))
    });
    Body::from_stream(stream)
}

async fn screenshot(
    State(state): State<SharedState>,
    Path(_vendor): Path<String>,
    Query(query): Query<HashMap<String, String>>,
    headers: HeaderMap,
) -> Response {
    if let Err(response) = authenticate(&state, &headers, &query, READ).await {
        return response;
    }
    let Some(device) = query.get("device") else {
        return (StatusCode::BAD_REQUEST, "device is required").into_response();
    };
    match state.devices.screenshot(device).await {
        Ok(frame) => (
            [
                (header::CONTENT_TYPE, "image/png"),
                (header::CACHE_CONTROL, "no-store"),
            ],
            frame.png,
        )
            .into_response(),
        Err(error) => device_error(&error),
    }
}

async fn input_socket(
    State(state): State<SharedState>,
    Query(query): Query<HashMap<String, String>>,
    headers: HeaderMap,
    upgrade: WebSocketUpgrade,
) -> Response {
    if let Err(response) = authenticate(&state, &headers, &query, OPERATE).await {
        return response;
    }
    let Some(device) = query.get("device").cloned() else {
        return (StatusCode::BAD_REQUEST, "device is required").into_response();
    };
    let (summary, backend) = match state.devices.locate(&device).await {
        Ok(found) => found,
        Err(error) => return device_error(&error),
    };
    let queue = match state.devices.input(&summary.id).await {
        Ok(queue) => queue,
        Err(error) => return device_error(&error),
    };
    let unavailable = state.devices.input_unavailable(summary.platform);
    upgrade.on_upgrade(move |socket| async move {
        input_connection(socket, state, summary.id, backend, queue, unavailable).await;
    })
}

/// The 0x82 screen config: the screen's size in its current orientation.
fn screen_config(width: u32, height: u32, unavailable: bool) -> Value {
    let mut config = json!({
        "width": width,
        "height": height,
        "orientation": if width > height { "landscape_left" } else { "portrait" },
    });
    if unavailable {
        config["inputUnavailable"] = json!(true);
    }
    config
}

/// Whether a frame is wider than tall; a change means the screen rotated.
fn frame_landscape(frames: &watch::Receiver<super::live::LiveState>) -> Option<bool> {
    let state = frames.borrow();
    let frame = state.frame.as_ref()?;
    Some(frame.screen_width > frame.screen_height)
}

fn tagged(tag: u8, payload: &Value) -> Message {
    let mut bytes = vec![tag];
    bytes.extend_from_slice(payload.to_string().as_bytes());
    Message::Binary(bytes.into())
}

/// Input for one client. The device's live frames, while someone watches it, tell when it
/// rotates: then the size is read again, the client gets a new 0x82 config, and touches map onto
/// the rotated screen.
async fn input_connection(
    socket: WebSocket,
    state: SharedState,
    device: String,
    backend: std::sync::Arc<dyn t3_devices::DeviceBackend>,
    queue: std::sync::Arc<super::input::InputQueue>,
    unavailable: Option<String>,
) {
    let (mut sink, mut stream) = socket.split();
    let (width, height) = backend.display_size(&device).await.unwrap_or((0, 0));
    if width > 0 && height > 0 {
        let config = screen_config(width, height, unavailable.is_some());
        let _ = sink.send(tagged(TAG_SCREEN_CONFIG, &config)).await;
    }
    let _ = sink
        .send(Message::Binary(vec![TAG_INPUT_ADMITTED].into()))
        .await;
    let mut landscape = (width > 0 && height > 0).then_some(width > height);
    let mut frames = state.devices.watching(&device);
    let mut look = tokio::time::interval(RELOOK);
    loop {
        let message = tokio::select! {
            message = stream.next() => message,
            changed = async {
                match frames.as_mut() {
                    Some(frames) => frames.changed().await.is_ok(),
                    None => std::future::pending().await,
                }
            } => {
                if !changed {
                    frames = None;
                    continue;
                }
                let now = frames.as_ref().and_then(frame_landscape);
                if now.is_some() && now != landscape {
                    landscape = now;
                    queue.resized();
                    if let Ok((width, height)) = backend.display_size(&device).await {
                        let config = screen_config(width, height, unavailable.is_some());
                        if sink.send(tagged(TAG_SCREEN_CONFIG, &config)).await.is_err() {
                            return;
                        }
                    }
                }
                continue;
            }
            _ = look.tick(), if frames.is_none() => {
                frames = state.devices.watching(&device);
                continue;
            }
        };
        let Some(Ok(message)) = message else { break };
        let Message::Binary(bytes) = message else {
            if matches!(message, Message::Close(_)) {
                break;
            }
            continue;
        };
        if unavailable.is_some() {
            continue;
        }
        if let Some(gesture) = parse_gesture(&bytes) {
            queue.send(gesture);
        }
    }
}

fn parse_gesture(bytes: &[u8]) -> Option<Gesture> {
    let (&tag, rest) = bytes.split_first()?;
    let payload: Value = serde_json::from_slice(rest).ok()?;
    match tag {
        TAG_TOUCH => {
            let phase = match payload.get("type")?.as_str()? {
                "begin" => Phase::Begin,
                "move" => Phase::Move,
                "end" => Phase::End,
                _ => return None,
            };
            Some(Gesture::Touch {
                phase,
                x: payload.get("x")?.as_f64()?,
                y: payload.get("y")?.as_f64()?,
            })
        }
        TAG_BUTTON => Some(Gesture::Button(match payload.get("button")?.as_str()? {
            "home" => Button::Home,
            "back" => Button::Back,
            "app_switcher" => Button::AppSwitcher,
            "lock" => Button::Lock,
            _ => return None,
        })),
        TAG_KEY => Some(Gesture::Key {
            down: payload.get("type")?.as_str()? == "down",
            usage: u16::try_from(payload.get("usage")?.as_u64()?).ok()?,
        }),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_serve_sim_input() {
        let touch = [&[TAG_TOUCH][..], br#"{"type":"begin","x":0.5,"y":0.25}"#].concat();
        assert_eq!(
            parse_gesture(&touch),
            Some(Gesture::Touch {
                phase: Phase::Begin,
                x: 0.5,
                y: 0.25
            })
        );
        let button = [&[TAG_BUTTON][..], br#"{"button":"app_switcher"}"#].concat();
        assert_eq!(
            parse_gesture(&button),
            Some(Gesture::Button(Button::AppSwitcher))
        );
        let key = [&[TAG_KEY][..], br#"{"type":"down","usage":4}"#].concat();
        assert_eq!(
            parse_gesture(&key),
            Some(Gesture::Key {
                down: true,
                usage: 4
            })
        );
        assert_eq!(parse_gesture(&[0x10, b'{', b'}']), None);
    }

    #[test]
    fn screen_config_follows_rotation() {
        assert_eq!(
            screen_config(2400, 1080, false),
            json!({"width": 2400, "height": 1080, "orientation": "landscape_left"})
        );
        assert_eq!(screen_config(1080, 2400, true)["orientation"], "portrait");
        assert_eq!(screen_config(1080, 2400, true)["inputUnavailable"], true);
        let frame = |w, h| super::super::live::LiveState {
            frame: Some(std::sync::Arc::new(super::super::LiveFrame {
                jpeg: Vec::new(),
                screen_width: w,
                screen_height: h,
            })),
            error: None,
        };
        let (tx, rx) = watch::channel(frame(540, 1200));
        assert_eq!(frame_landscape(&rx), Some(false));
        tx.send_replace(frame(1200, 540));
        assert_eq!(frame_landscape(&rx), Some(true));
    }

    #[test]
    fn frames_avcc_records() {
        assert_eq!(
            &avcc_record(TAG_SEED, b"ab")[..],
            &[0, 0, 0, 3, 4, b'a', b'b']
        );
        assert_eq!(&avcc_record(0, b"")[..], &[0, 0, 0, 1, 0]);
    }
}
