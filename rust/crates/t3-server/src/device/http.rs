//! `/api/device-hub/*`: the subset of expo-device-hub's serve-sim API the web Device panel (and the
//! desktop panel) uses, served from `t3-devices` for every platform:
//!
//! - `GET vendor/serve-sim/helper/<device>/stream.avcc`: the AVCC record stream
//!   (`[u32 BE length][u8 tag][payload]`) as serve-sim sends it: an `avcC` description (tag 1),
//!   then H.264 key frames (2) and deltas (3) at the device's resolution, which `stream.ts`
//!   decodes with WebCodecs. Without an H.264 encoder, or with `codec=jpeg` (the desktop app on
//!   another machine, which adds `maxWidth`/`maxHeight` in device pixels), each new screen is a
//!   JPEG "seed" record (tag 4) instead. A 5-byte record with an unknown tag keeps a still
//!   screen's stream from timing out.
//! - `GET vendor/t3/api/local-frames?device=`: for the desktop app on this machine, the screen
//!   through shared memory, unencoded (this server only; see [`local_frames`]).
//! - `GET vendor/serve-sim/helper/ws?device=`: input. Client tags 0x03 touch, 0x04 button,
//!   0x06 HID key, 0x07 orientation; the server sends 0x82 screen config, then 0x83 input
//!   admitted.
//! - `GET vendor/serve-sim/helper/<device>/stream.mjpeg`: the same screens as MJPEG
//!   (`multipart/x-mixed-replace`), for a browser without WebCodecs.
//! - `GET vendor/serve-emu/ws?device=`: Android video (H.264 in SEMU packets) and input
//!   ([`super::emu`]); `video=0` carries input only.
//! - `GET|POST vendor/serve-{sim,emu}/api/screenshot?device=`: a PNG.
//! - `GET vendor/serve-sim/helper/<device>/ax`, `GET vendor/serve-emu/api/accessibility?device=`:
//!   the elements the panel's accessibility frames outline.
//! - `GET|POST vendor/serve-emu/api/fold?device=`: an Android foldable's posture.
//! - `GET vendor/serve-sim/helper/<device>/{config,health,foreground}`: the screen config, `ok`
//!   while the simulator exists, and the app in front.
//! - `GET vendor/serve-sim/appstate?device=`, `GET vendor/serve-sim/api/event-log[/events]`: the
//!   app in front and what was done through the input socket, as server-sent events.
//!
//! The iPhone Duo's hinge and panel feeds are not served: serve-sim reads and moves the hinge
//! through Xcode's private frameworks. The panel shows those controls only when the screen config
//! says `supportsHingeAngle`, which this one never does.
//!
//! Auth is the session cookie or bearer, or a `wsTicket` minted for `media`.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use tokio::sync::watch;

use axum::Router;
use axum::body::{Body, Bytes};
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{any, get};
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use t3_devices::Button;

use super::events::Recorder;
use super::input::{Gesture, Phase};
use super::{DeviceError, HOST_ID, HUB_BASE_PATH, video};
use crate::SharedState;
use crate::auth::Session;

const READ: &str = "orchestration:read";
const OPERATE: &str = "orchestration:operate";
const KEEPALIVE: Duration = Duration::from_secs(5);
/// How often an input socket looks for a live view to follow rotations by, while none runs.
const RELOOK: Duration = Duration::from_secs(2);
const EVENT_KEEPALIVE: Duration = Duration::from_secs(15);
/// How long an app takes to come to the front after a touch.
const FOREGROUND_SETTLES: Duration = Duration::from_secs(1);
/// How often the app in front is read when nothing was done here; an agent may have opened one.
const FOREGROUND_REREAD: Duration = Duration::from_secs(15);

const TAG_SEED: u8 = 4;
pub(super) const TAG_TOUCH: u8 = 0x03;
pub(super) const TAG_BUTTON: u8 = 0x04;
pub(super) const TAG_KEY: u8 = 0x06;
pub(super) const TAG_ORIENTATION: u8 = 0x07;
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
        .route(
            &format!("{base}/vendor/serve-sim/helper/{{device}}/ax"),
            get(apple_accessibility),
        )
        .route(
            &format!("{base}/vendor/serve-sim/helper/{{device}}/config"),
            get(apple_config),
        )
        .route(
            &format!("{base}/vendor/serve-sim/helper/{{device}}/health"),
            get(apple_health),
        )
        .route(
            &format!("{base}/vendor/serve-sim/helper/{{device}}/foreground"),
            get(apple_foreground),
        )
        .route(&format!("{base}/vendor/serve-sim/appstate"), get(app_state))
        .route(
            &format!("{base}/vendor/serve-sim/api/event-log"),
            get(event_log),
        )
        .route(
            &format!("{base}/vendor/serve-sim/api/event-log/events"),
            get(event_feed),
        )
        .route(
            &format!("{base}/vendor/serve-emu/api/accessibility"),
            get(android_accessibility),
        )
        .route(
            &format!("{base}/vendor/serve-emu/api/fold"),
            get(read_fold).post(set_fold),
        )
        .route(&format!("{base}/vendor/serve-emu/ws"), get(emu_socket))
        .route(
            &format!("{base}/vendor/t3/api/local-frames"),
            get(local_frames),
        )
        .route(
            &format!("{base}/vendor/{{vendor}}/api/screenshot"),
            get(screenshot).post(screenshot),
        )
        .route(
            &format!("{base}/{{*path}}"),
            any(|| async { (StatusCode::NOT_FOUND, "Not Found") }),
        )
        .method_not_allowed_fallback(|| async {
            (StatusCode::METHOD_NOT_ALLOWED, "Method Not Allowed")
        })
}

/// Checks the request's credential, then gives Node's answer while no hub runs.
async fn admit(
    state: &SharedState,
    headers: &HeaderMap,
    query: &HashMap<String, String>,
    scope: &str,
) -> Result<Session, Response> {
    let session = crate::http::authenticate_media(state, headers, query, scope).await?;
    let known_host = query.get("hostId").is_none_or(|host| host == HOST_ID);
    if !known_host || !state.devices.hub_running() {
        return Err((StatusCode::SERVICE_UNAVAILABLE, super::HUB_OFF).into_response());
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
    let session = match admit(&state, &headers, &query, READ).await {
        Ok(session) => session,
        Err(response) => return response,
    };
    let hub = match state.devices.watch(&device).await {
        Ok(hub) => hub,
        Err(error) => return helper_error(&error),
    };
    let size = |key: &str| {
        query
            .get(key)
            .and_then(|v| v.parse::<u32>().ok())
            .filter(|v| *v > 0)
            .unwrap_or(u32::MAX)
    };
    let max = (size("maxWidth"), size("maxHeight"));
    let mut codec = if query.get("codec").map(String::as_str) == Some("jpeg") {
        None
    } else {
        video::codec().await
    };
    let mut frames = hub.state();
    let body = async_stream(closing(&state, session), move |tx| async move {
        // The hub lives as long as this body: dropping the response stops the source.
        let _hub = hub;
        let mut sent: Option<Arc<super::LiveFrame>> = None;
        let mut encoder: Option<video::Encoder> = None;
        let mut packets = video::AvccPackets::default();
        loop {
            let current = frames.borrow_and_update().clone();
            if let Some(frame) = &current.frame
                && !sent.as_ref().is_some_and(|s| Arc::ptr_eq(s, frame))
            {
                sent = Some(frame.clone());
                if encoder.as_ref().is_some_and(|e| !e.fits(frame)) {
                    encoder = None;
                }
                if encoder.is_none()
                    && let Some(chosen) = codec
                {
                    match video::Encoder::start(frame, chosen) {
                        Ok(started) => encoder = Some(started),
                        Err(error) => {
                            eprintln!("t3-server: H.264 encoder: {error}; sending JPEG");
                            codec = None;
                        }
                    }
                }
                match &encoder {
                    Some(encoder) => encoder.feed(frame.clone()),
                    None => {
                        let Some(jpeg) = seed(frame.clone(), max).await else {
                            return;
                        };
                        if tx.send(avcc_record(TAG_SEED, &jpeg)).await.is_err() {
                            return;
                        }
                    }
                }
            } else if current.error.is_some() {
                return;
            }
            tokio::select! {
                changed = tokio::time::timeout(KEEPALIVE, frames.changed()) => match changed {
                    Ok(Ok(())) => {}
                    Ok(Err(_)) => return,
                    Err(_) => {
                        if tx.send(avcc_record(0, &[])).await.is_err() {
                            return;
                        }
                    }
                },
                unit = video::next_unit(&mut encoder) => {
                    let Some(unit) = unit else {
                        // The encoder died; the next frame starts another on a key frame.
                        encoder = None;
                        sent = None;
                        continue;
                    };
                    for (tag, payload) in packets.push(&unit) {
                        if tx.send(avcc_record(tag, &payload)).await.is_err() {
                            return;
                        }
                    }
                }
            }
        }
    });
    Response::builder()
        .header(header::CONTENT_TYPE, "application/octet-stream")
        .header(header::CACHE_CONTROL, "no-store, no-transform")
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
    let session = match admit(&state, &headers, &query, READ).await {
        Ok(session) => session,
        Err(response) => return response,
    };
    let hub = match state.devices.watch(&device).await {
        Ok(hub) => hub,
        Err(error) => return helper_error(&error),
    };
    let mut frames = hub.state();
    let body = async_stream(closing(&state, session), move |tx| async move {
        let _hub = hub;
        let mut sent: Option<Arc<super::LiveFrame>> = None;
        loop {
            let current = frames.borrow_and_update().clone();
            if let Some(frame) = &current.frame
                && !sent.as_ref().is_some_and(|s| Arc::ptr_eq(s, frame))
            {
                sent = Some(frame.clone());
                let Some(jpeg) = seed(frame.clone(), (u32::MAX, u32::MAX)).await else {
                    return;
                };
                if tx.send(mjpeg_part(&jpeg)).await.is_err() {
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
        .header(header::CACHE_CONTROL, "no-store, no-transform")
        .body(body)
        .expect("stream response")
}

/// A frame as JPEG fitting `max` (device pixels), encoded off the runtime. At full size the
/// frame's shared JPEG is used, so viewers of one device encode it once.
async fn seed(frame: Arc<super::LiveFrame>, max: (u32, u32)) -> Option<Vec<u8>> {
    tokio::task::spawn_blocking(move || {
        if frame.width <= max.0 && frame.height <= max.1 {
            frame.jpeg().map(<[u8]>::to_vec)
        } else {
            super::live::jpeg(
                frame.view(),
                max.0,
                max.1,
                &mut t3_devices::pixels::Scaler::default(),
            )
        }
    })
    .await
    .ok()?
    .inspect_err(|error| eprintln!("t3-server: device frame: {error}"))
    .ok()
}

/// Where rings and the files proving a viewer shares this machine go.
fn shared_memory_dir() -> PathBuf {
    let shm = PathBuf::from("/dev/shm");
    if shm.is_dir() {
        shm
    } else {
        std::env::temp_dir()
    }
}

/// Removes the proof file and stops the ring writer when a local viewer leaves.
struct LocalViewer {
    proof: PathBuf,
    writer: Option<tokio::task::AbortHandle>,
}

impl Drop for LocalViewer {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.proof);
        if let Some(writer) = &self.writer {
            writer.abort();
        }
    }
}

/// The device's screen for a viewer on this machine, without encoding: the response's first
/// line is `{"proof": <path>}`, a file (mode 0600) holding the path of a frame ring in x86sim's
/// layout. Only a process on this machine can read it, so a client that can is local and reads
/// frames straight from shared memory; one that cannot uses the AVCC stream. An x86sim device's
/// own ring is named directly; for other devices this server writes one from the live view.
/// Both stay valid while the response is open (newlines every few seconds keep it alive).
async fn local_frames(
    State(state): State<SharedState>,
    Query(query): Query<HashMap<String, String>>,
    headers: HeaderMap,
) -> Response {
    use std::io::Write as _;
    use std::os::unix::fs::OpenOptionsExt as _;

    let session = match admit(&state, &headers, &query, READ).await {
        Ok(session) => session,
        Err(response) => return response,
    };
    let Some(device) = query.get("device") else {
        return (StatusCode::BAD_REQUEST, "device is required").into_response();
    };
    let (summary, backend) = match state.devices.locate(device).await {
        Ok(found) => found,
        Err(error) => return device_error(&error),
    };
    let dir = shared_memory_dir();
    let id = uuid::Uuid::new_v4();
    let (ring, writer) = match backend.frame_ring(&summary.id).await {
        Some(ring) => (ring, None),
        None => {
            let hub = match state.devices.watch(&summary.id).await {
                Ok(hub) => hub,
                Err(error) => return device_error(&error),
            };
            let path = dir.join(format!("t3-frames-{id}.ring"));
            let writer = match t3_devices::RingWriter::create(path.clone()) {
                Ok(writer) => writer,
                Err(error) => {
                    return (StatusCode::INTERNAL_SERVER_ERROR, error.to_string()).into_response();
                }
            };
            (
                path,
                Some(tokio::spawn(write_ring(hub, writer)).abort_handle()),
            )
        }
    };
    let proof = dir.join(format!("t3-local-{id}"));
    let written = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&proof)
        .and_then(|mut file| file.write_all(ring.to_string_lossy().as_bytes()));
    let viewer = LocalViewer { proof, writer };
    if let Err(error) = written {
        return (StatusCode::INTERNAL_SERVER_ERROR, error.to_string()).into_response();
    }
    let first = format!("{}\n", json!({"proof": viewer.proof.to_string_lossy()}));
    let body = async_stream(closing(&state, session), move |tx| async move {
        let _viewer = viewer;
        if tx.send(Bytes::from(first)).await.is_err() {
            return;
        }
        loop {
            tokio::time::sleep(KEEPALIVE).await;
            if tx.send(Bytes::from_static(b"\n")).await.is_err() {
                return;
            }
        }
    });
    Response::builder()
        .header(header::CONTENT_TYPE, "application/x-ndjson")
        .header(header::CACHE_CONTROL, "no-store, no-transform")
        .body(body)
        .expect("stream response")
}

/// Copies each new frame of the live view into `writer`'s ring.
async fn write_ring(hub: Arc<super::LiveHub>, writer: t3_devices::RingWriter) {
    let mut frames = hub.state();
    let mut writer = Some(writer);
    let mut sent: Option<Arc<super::LiveFrame>> = None;
    loop {
        let current = frames.borrow_and_update().frame.clone();
        if let Some(frame) = current
            && !sent.as_ref().is_some_and(|s| Arc::ptr_eq(s, &frame))
            && let Some(mut ring) = writer.take()
        {
            sent = Some(frame.clone());
            let Ok(ring) = tokio::task::spawn_blocking(move || {
                if let Err(error) = ring.publish(frame.view()) {
                    eprintln!("t3-server: frame ring {}: {error}", ring.path().display());
                }
                ring
            })
            .await
            else {
                return;
            };
            writer = Some(ring);
        }
        if frames.changed().await.is_err() {
            return;
        }
    }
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
    let session = match admit(&state, &headers, &query, READ).await {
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
    let stopped = closing(&state, session);
    upgrade.on_upgrade(move |socket| async move {
        tokio::select! {
            () = super::emu::serve(socket, hub, input, video) => {}
            () = stopped => {}
        }
    })
}

/// Completes when a viewer or an input socket must go: device support is turned off, or its
/// session ends.
fn closing(state: &SharedState, session: Session) -> impl Future<Output = ()> + Send + 'static {
    let stopped = state.devices.stopped();
    let ended = crate::http::session_ended(state.clone(), session);
    async move {
        tokio::select! {
            () = stopped => {}
            () = ended => {}
        }
    }
}

/// A body fed by `produce` through a small channel; the producer stops when the client goes, or
/// when `stopped` completes.
fn async_stream<F, Fut>(stopped: impl Future<Output = ()> + Send + 'static, produce: F) -> Body
where
    F: FnOnce(tokio::sync::mpsc::Sender<Bytes>) -> Fut,
    Fut: Future<Output = ()> + Send + 'static,
{
    let (tx, rx) = tokio::sync::mpsc::channel::<Bytes>(2);
    let produced = produce(tx);
    tokio::spawn(async move {
        tokio::select! {
            () = produced => {}
            () = stopped => {}
        }
    });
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
    if let Err(response) = admit(&state, &headers, &query, READ).await {
        return response;
    }
    let Some(device) = query.get("device") else {
        return (StatusCode::BAD_REQUEST, "device is required").into_response();
    };
    match state.devices.screenshot(device).await {
        Ok(frame) => (
            [
                (header::CONTENT_TYPE, "image/png"),
                (header::CACHE_CONTROL, "no-store, no-transform"),
            ],
            frame.png,
        )
            .into_response(),
        Err(error) => device_error(&error),
    }
}

/// Marks a hub answer: data for this origin's own pages only, never a page itself.
fn as_hub_answer(headers: &mut HeaderMap) {
    for (name, value) in [
        (header::CACHE_CONTROL, "no-store, no-transform"),
        (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
        (
            header::CONTENT_SECURITY_POLICY,
            "default-src 'none'; sandbox",
        ),
    ] {
        headers.insert(name, header::HeaderValue::from_static(value));
    }
}

fn hub_json(status: StatusCode, body: Value) -> Response {
    let mut response = (status, axum::Json(body)).into_response();
    as_hub_answer(response.headers_mut());
    response
}

async fn apple_accessibility(
    State(state): State<SharedState>,
    Path(device): Path<String>,
    Query(query): Query<HashMap<String, String>>,
    headers: HeaderMap,
) -> Response {
    if let Err(response) = admit(&state, &headers, &query, READ).await {
        return response;
    }
    let (device, backend) = match state.devices.locate(&device).await {
        Ok(found) => found,
        Err(error) => return helper_error(&error),
    };
    match backend
        .accessibility(&device.id, &crate::time::now_iso())
        .await
    {
        Ok(tree) => hub_json(StatusCode::OK, tree),
        Err(error) => hub_json(
            StatusCode::SERVICE_UNAVAILABLE,
            json!({"error": "ax_unavailable", "message": error.to_string()}),
        ),
    }
}

/// The simulator `device` names, or serve-sim's answer without one.
async fn simulator(
    state: &SharedState,
    device: Option<&str>,
) -> Result<(String, Arc<dyn t3_devices::DeviceBackend>), Response> {
    let found = match device {
        Some(device) => state.devices.locate(device).await.ok(),
        None => None,
    };
    found
        .filter(|(device, _)| device.platform == t3_devices::Platform::Ios)
        .map(|(device, backend)| (device.id, backend))
        .ok_or_else(no_simulator)
}

fn no_simulator() -> Response {
    let mut answer = (StatusCode::NOT_FOUND, "No serve-sim device").into_response();
    as_hub_answer(answer.headers_mut());
    answer
}

/// The answer of a `helper/<device>` route that could not reach its device.
fn helper_error(error: &DeviceError) -> Response {
    match error {
        DeviceError::NotFound(_) => no_simulator(),
        _ => device_error(error),
    }
}

async fn apple_config(
    State(state): State<SharedState>,
    Path(device): Path<String>,
    Query(query): Query<HashMap<String, String>>,
    headers: HeaderMap,
) -> Response {
    if let Err(response) = admit(&state, &headers, &query, READ).await {
        return response;
    }
    let (device, backend) = match simulator(&state, Some(&device)).await {
        Ok(found) => found,
        Err(response) => return response,
    };
    let (width, height) = backend.display_size(&device).await.unwrap_or((0, 0));
    let turned = state.devices.turned(&device);
    let unavailable = state
        .devices
        .input_unavailable(t3_devices::Platform::Ios)
        .is_some();
    let config = screen_config(width, height, turned.as_deref(), unavailable);
    hub_json(StatusCode::OK, config)
}

async fn apple_health(
    State(state): State<SharedState>,
    Path(device): Path<String>,
    Query(query): Query<HashMap<String, String>>,
    headers: HeaderMap,
) -> Response {
    if let Err(response) = admit(&state, &headers, &query, READ).await {
        return response;
    }
    match simulator(&state, Some(&device)).await {
        Ok(_) => hub_json(StatusCode::OK, json!({"status": "ok"})),
        Err(response) => response,
    }
}

async fn apple_foreground(
    State(state): State<SharedState>,
    Path(device): Path<String>,
    Query(query): Query<HashMap<String, String>>,
    headers: HeaderMap,
) -> Response {
    if let Err(response) = admit(&state, &headers, &query, READ).await {
        return response;
    }
    let (device, backend) = match simulator(&state, Some(&device)).await {
        Ok(found) => found,
        Err(response) => return response,
    };
    match backend.snapshot(&device).await {
        Ok(snapshot) => hub_json(StatusCode::OK, json!({"bundleId": snapshot.app})),
        Err(error) => hub_json(
            StatusCode::SERVICE_UNAVAILABLE,
            json!({"error": "foreground_unavailable", "message": error.to_string()}),
        ),
    }
}

/// Server-sent events, begun with the comment serve-sim sends first.
fn event_stream(body: Body) -> Response {
    let mut response = (
        [
            (header::CONTENT_TYPE, "text/event-stream"),
            (header::HeaderName::from_static("x-accel-buffering"), "no"),
        ],
        body,
    )
        .into_response();
    as_hub_answer(response.headers_mut());
    response
}

fn event_data(value: &Value) -> Bytes {
    Bytes::from(format!("data: {value}\n\n"))
}

const EVENT_COMMENT: Bytes = Bytes::from_static(b":\n\n");

/// The app in front of a simulator, read again after something was done to it.
async fn app_state(
    State(state): State<SharedState>,
    Query(query): Query<HashMap<String, String>>,
    headers: HeaderMap,
) -> Response {
    let session = match admit(&state, &headers, &query, READ).await {
        Ok(session) => session,
        Err(response) => return response,
    };
    let device = query.get("device").map(String::as_str);
    let (device, backend) = match simulator(&state, device).await {
        Ok(found) => found,
        Err(response) => return response,
    };
    let mut touched = state.devices.events.subscribe();
    event_stream(async_stream(closing(&state, session), |tx| async move {
        if tx.send(EVENT_COMMENT).await.is_err() {
            return;
        }
        let mut shown = None;
        loop {
            let app = backend.snapshot(&device).await.ok().and_then(|s| s.app);
            if app.is_some() && app != shown {
                if tx
                    .send(event_data(&json!({"bundleId": app})))
                    .await
                    .is_err()
                {
                    return;
                }
                shown = app;
            }
            let was_touched = async {
                loop {
                    match touched.recv().await {
                        Ok(event) if event["device"] != device.as_str() => {}
                        _ => return,
                    }
                }
            };
            tokio::select! {
                () = was_touched => tokio::time::sleep(FOREGROUND_SETTLES).await,
                () = tokio::time::sleep(FOREGROUND_REREAD) => {}
                () = tx.closed() => return,
            }
        }
    }))
}

fn listed_events(state: &SharedState, query: &HashMap<String, String>) -> Value {
    let number = |key: &str| query.get(key).and_then(|value| value.trim().parse().ok());
    let device = query.get("device").map(String::as_str);
    let events = &state.devices.events;
    json!({"events": events.list(device, number("since"), number("limit"))})
}

async fn event_log(
    State(state): State<SharedState>,
    Query(query): Query<HashMap<String, String>>,
    headers: HeaderMap,
) -> Response {
    if let Err(response) = admit(&state, &headers, &query, READ).await {
        return response;
    }
    hub_json(StatusCode::OK, listed_events(&state, &query))
}

async fn event_feed(
    State(state): State<SharedState>,
    Query(query): Query<HashMap<String, String>>,
    headers: HeaderMap,
) -> Response {
    let session = match admit(&state, &headers, &query, READ).await {
        Ok(session) => session,
        Err(response) => return response,
    };
    let mut added = state.devices.events.subscribe();
    let known = listed_events(&state, &query);
    let device = query.get("device").cloned();
    event_stream(async_stream(closing(&state, session), |tx| async move {
        if tx.send(EVENT_COMMENT).await.is_err() || tx.send(event_data(&known)).await.is_err() {
            return;
        }
        loop {
            let sent = tokio::select! {
                event = added.recv() => match event {
                    Ok(event) => {
                        if device.as_deref().is_some_and(|device| event["device"] != device) {
                            continue;
                        }
                        event_data(&json!({"event": event}))
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => return,
                },
                () = tokio::time::sleep(EVENT_KEEPALIVE) => EVENT_COMMENT,
                () = tx.closed() => return,
            };
            if tx.send(sent).await.is_err() {
                return;
            }
        }
    }))
}

/// serve-emu's answer: the value, or its error with a 400.
async fn emu_answer<Fut>(
    state: &SharedState,
    query: &HashMap<String, String>,
    ask: impl FnOnce(String, Arc<dyn t3_devices::DeviceBackend>) -> Fut,
) -> Response
where
    Fut: Future<Output = Result<Value, String>>,
{
    let Some(device) = query.get("device") else {
        return (StatusCode::BAD_REQUEST, "device is required").into_response();
    };
    let (device, backend) = match state.devices.locate(device).await {
        Ok(found) => found,
        Err(error) => return device_error(&error),
    };
    match ask(device.id, backend).await {
        Ok(answer) => hub_json(StatusCode::OK, answer),
        Err(error) => hub_json(
            StatusCode::BAD_REQUEST,
            json!({"ok": false, "error": error}),
        ),
    }
}

async fn android_accessibility(
    State(state): State<SharedState>,
    Query(query): Query<HashMap<String, String>>,
    headers: HeaderMap,
) -> Response {
    if let Err(response) = admit(&state, &headers, &query, READ).await {
        return response;
    }
    emu_answer(&state, &query, async |device, backend| {
        let at = crate::time::now_iso();
        let answer = backend.accessibility(&device, &at).await;
        answer.map_err(|error| error.to_string())
    })
    .await
}

async fn read_fold(
    State(state): State<SharedState>,
    Query(query): Query<HashMap<String, String>>,
    headers: HeaderMap,
) -> Response {
    if let Err(response) = admit(&state, &headers, &query, READ).await {
        return response;
    }
    emu_answer(&state, &query, async |device, backend| {
        let fold = backend.fold(&device, None).await;
        fold.map(|fold| json!({"ok": true, "fold": fold}))
            .map_err(|error| error.to_string())
    })
    .await
}

/// `parseFoldRequest`, for the postures the panel's buttons send. An exact `hingeAngle`, which no
/// T3 client sends, is refused.
fn fold_request(body: &[u8]) -> Result<t3_devices::FoldPosture, String> {
    let body: Value =
        serde_json::from_slice(body).map_err(|_| "request body is not valid JSON".to_owned())?;
    let Some(body) = body.as_object() else {
        return Err("fold payload must be an object".into());
    };
    if body.contains_key("hingeAngle") {
        return Err("This server sets a posture only, not a hinge angle".into());
    }
    match body.get("posture").and_then(Value::as_str) {
        Some("closed") => Ok(t3_devices::FoldPosture::Closed),
        Some("opened") => Ok(t3_devices::FoldPosture::Opened),
        _ => Err("posture must be closed or opened".into()),
    }
}

async fn set_fold(
    State(state): State<SharedState>,
    Query(query): Query<HashMap<String, String>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if let Err(response) = admit(&state, &headers, &query, OPERATE).await {
        return response;
    }
    emu_answer(&state, &query, async |device, backend| {
        let posture = fold_request(&body)?;
        let fold = backend.fold(&device, Some(posture)).await;
        fold.map(|fold| json!({"ok": true, "fold": fold}))
            .map_err(|error| error.to_string())
    })
    .await
}

async fn input_socket(
    State(state): State<SharedState>,
    Query(query): Query<HashMap<String, String>>,
    headers: HeaderMap,
    upgrade: WebSocketUpgrade,
) -> Response {
    let session = match admit(&state, &headers, &query, OPERATE).await {
        Ok(session) => session,
        Err(response) => return response,
    };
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
    let stopped = closing(&state, session);
    upgrade.on_upgrade(move |socket| async move {
        tokio::select! {
            () = input_connection(socket, state, summary.id, backend, queue, unavailable) => {}
            () = stopped => {}
        }
    })
}

/// The 0x82 screen config: the screen's size, and the orientation `turned` to if the client asked
/// for one. An Apple framebuffer can stay portrait while the device is on its side; the panel
/// turns such a picture by the orientation.
fn screen_config(width: u32, height: u32, turned: Option<&str>, unavailable: bool) -> Value {
    let landscape = width > height;
    let orientation = turned
        .filter(|turned| !landscape || turned.starts_with("landscape"))
        .unwrap_or(if landscape {
            "landscape_left"
        } else {
            "portrait"
        });
    let mut config = json!({"width": width, "height": height, "orientation": orientation});
    if unavailable {
        config["inputUnavailable"] = json!(true);
    }
    config
}

/// Whether a frame is wider than tall; a change means the screen rotated.
fn frame_landscape(frames: &watch::Receiver<super::live::LiveState>) -> Option<bool> {
    let state = frames.borrow();
    let frame = state.frame.as_ref()?;
    Some(frame.width > frame.height)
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
    backend: Arc<dyn t3_devices::DeviceBackend>,
    queue: Arc<super::input::InputQueue>,
    unavailable: Option<String>,
) {
    let (mut sink, mut stream) = socket.split();
    let (width, height) = backend.display_size(&device).await.unwrap_or((0, 0));
    if width > 0 && height > 0 {
        let turned = state.devices.turned(&device);
        let config = screen_config(width, height, turned.as_deref(), unavailable.is_some());
        let _ = sink.send(tagged(TAG_SCREEN_CONFIG, &config)).await;
    }
    let _ = sink
        .send(Message::Binary(vec![TAG_INPUT_ADMITTED].into()))
        .await;
    let mut landscape = (width > 0 && height > 0).then_some(width > height);
    let mut recorder = Recorder::new(&state.devices.events, &device);
    recorder.screen = (width, height);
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
                        recorder.screen = (width, height);
                        let turned = state.devices.turned(&device);
                        let config =
                            screen_config(width, height, turned.as_deref(), unavailable.is_some());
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
        recorder.record(&bytes);
        if let Some(orientation) = parse_orientation(&bytes) {
            if let Err(error) = backend.orient(&device, &orientation).await {
                eprintln!("t3-server: rotate {device}: {error}");
                continue;
            }
            state.devices.set_turned(&device, orientation.clone());
            queue.resized();
            if let Ok((width, height)) = backend.display_size(&device).await {
                recorder.screen = (width, height);
                let config = screen_config(width, height, Some(&orientation), false);
                if sink.send(tagged(TAG_SCREEN_CONFIG, &config)).await.is_err() {
                    return;
                }
            }
            continue;
        }
        if let Some(gesture) = parse_gesture(&bytes) {
            queue.send(gesture);
        }
    }
}

fn parse_orientation(bytes: &[u8]) -> Option<String> {
    let payload: Value = serde_json::from_slice(bytes.strip_prefix(&[TAG_ORIENTATION])?).ok()?;
    let orientation = payload.get("orientation")?.as_str()?;
    [
        "portrait",
        "landscape_left",
        "portrait_upside_down",
        "landscape_right",
    ]
    .contains(&orientation)
    .then(|| orientation.to_owned())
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
            screen_config(2400, 1080, None, false),
            json!({"width": 2400, "height": 1080, "orientation": "landscape_left"})
        );
        assert_eq!(
            screen_config(1080, 2400, None, true),
            json!({"width": 1080, "height": 2400, "orientation": "portrait", "inputUnavailable": true})
        );
        // An Apple framebuffer that stays portrait is turned by the panel; a turn back by hand is
        // believed over the last request.
        let turned = |w, h, to| screen_config(w, h, Some(to), false)["orientation"].clone();
        assert_eq!(turned(1080, 2400, "landscape_right"), "landscape_right");
        assert_eq!(turned(2400, 1080, "portrait"), "landscape_left");
        let frame = |w, h| super::super::live::LiveState {
            frame: Some(Arc::new(super::super::LiveFrame::new(
                w,
                h,
                w * 3,
                t3_devices::PixelFormat::Rgb,
                vec![0; (w * h * 3) as usize].into(),
            ))),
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
