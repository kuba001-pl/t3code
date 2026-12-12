//! `/api/device-hub/*`: the subset of expo-device-hub's serve-sim API the web Device panel (and the
//! desktop panel) uses, served from `t3-devices` for every platform:
//!
//! - `GET vendor/serve-sim/helper/<device>/stream.avcc`: the AVCC record stream
//!   (`[u32 BE length][u8 tag][payload]`) carrying each new screen as a JPEG "seed" record
//!   (tag 4), which `stream.ts` paints without a video decoder. A 5-byte record with an unknown
//!   tag keeps a still screen's stream from timing out.
//! - `GET vendor/serve-sim/helper/ws?device=`: input. Client tags 0x03 touch, 0x04 button,
//!   0x06 HID key; the server sends 0x82 screen config, then 0x83 input admitted.
//! - `GET|POST vendor/serve-{sim,emu}/api/screenshot?device=`: a PNG.
//! - `POST vendor/t3/api/record?device=&seconds=`: an MP4 (this server only).
//!
//! Auth is the session cookie or bearer, or a `wsTicket` minted for `media`.

use std::collections::HashMap;
use std::time::Duration;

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
const RECORD_MAX_SECONDS: u32 = 60;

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
            &format!("{base}/vendor/{{vendor}}/api/screenshot"),
            get(screenshot).post(screenshot),
        )
        .route(
            &format!("{base}/vendor/t3/api/record"),
            axum::routing::post(record),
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

async fn record(
    State(state): State<SharedState>,
    Query(query): Query<HashMap<String, String>>,
    headers: HeaderMap,
) -> Response {
    if let Err(response) = authenticate(&state, &headers, &query, OPERATE).await {
        return response;
    }
    let Some(device) = query.get("device") else {
        return (StatusCode::BAD_REQUEST, "device is required").into_response();
    };
    let seconds = query
        .get("seconds")
        .and_then(|s| s.parse::<u32>().ok())
        .unwrap_or(3)
        .clamp(1, RECORD_MAX_SECONDS);
    match state.devices.record(device, seconds).await {
        Ok(mp4) => (
            [
                (header::CONTENT_TYPE, "video/mp4"),
                (header::CACHE_CONTROL, "no-store"),
            ],
            mp4,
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
        let (width, height) = backend.display_size(&summary.id).await.unwrap_or((0, 0));
        input_connection(socket, queue, width, height, unavailable).await;
    })
}

fn tagged(tag: u8, payload: &Value) -> Message {
    let mut bytes = vec![tag];
    bytes.extend_from_slice(payload.to_string().as_bytes());
    Message::Binary(bytes.into())
}

async fn input_connection(
    socket: WebSocket,
    queue: std::sync::Arc<super::input::InputQueue>,
    width: u32,
    height: u32,
    unavailable: Option<String>,
) {
    let (mut sink, mut stream) = socket.split();
    if width > 0 && height > 0 {
        let mut config = json!({
            "width": width,
            "height": height,
            "orientation": if width > height { "landscape_left" } else { "portrait" },
        });
        if unavailable.is_some() {
            config["inputUnavailable"] = json!(true);
        }
        let _ = sink.send(tagged(TAG_SCREEN_CONFIG, &config)).await;
    }
    let _ = sink
        .send(Message::Binary(vec![TAG_INPUT_ADMITTED].into()))
        .await;
    while let Some(Ok(message)) = stream.next().await {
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
    fn frames_avcc_records() {
        assert_eq!(
            &avcc_record(TAG_SEED, b"ab")[..],
            &[0, 0, 0, 3, 4, b'a', b'b']
        );
        assert_eq!(&avcc_record(0, b"")[..], &[0, 0, 0, 1, 0]);
    }
}
