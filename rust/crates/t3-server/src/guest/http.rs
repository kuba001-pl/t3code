//! Guest routes (`apps/server/src/guest/http.ts`) under `/api/guest`. The guest page names the
//! share it means with `?share=`; its session is the `t3_guest_<share>` cookie.

use std::time::Duration;

use axum::Router;
use axum::body::{Body, Bytes};
use axum::extract::{Request, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use serde_json::{Value, json};

use super::{Access, Upload};
use crate::SharedState;
use crate::orchestration::str_field;

const PREFIX: &str = "/api/guest";
const JSON_MAX_BODY_BYTES: usize = 64 * 1024;
const MULTIPART_MAX_BYTES: usize = super::uploads::GUEST_MESSAGE_MAX_ATTACHMENT_BYTES + 64 * 1024;
pub(crate) const HEARTBEAT_INTERVAL: Duration = Duration::from_secs(20);
pub(crate) const ACCESS_RECHECK_INTERVAL: Duration = Duration::from_secs(30);

pub fn routes() -> Router<SharedState> {
    Router::new()
        .route("/api/guest/redeem", post(redeem))
        .route("/api/guest/session", get(session))
        .route("/api/guest/messages", post(messages))
        .route("/api/guest/stream", get(stream))
        .route("/api/guest/render", get(render))
        .route("/api/guest/item", get(item))
        .route("/api/guest/history", get(history))
        .route("/api/guest/command-output", get(command_output))
        .route("/api/guest/attachment", get(attachment))
        .route("/api/guest/media", get(media))
}

fn with_no_store(mut response: Response) -> Response {
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

fn json_response(status: u16, body: &Value) -> Response {
    let mut response = (
        StatusCode::from_u16(status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR),
        [(header::CONTENT_TYPE, "application/json")],
        body.to_string(),
    )
        .into_response();
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

fn error_response(error: Access) -> Response {
    json_response(
        error.status(),
        &json!({"reason": error.reason(), "message": error.message()}),
    )
}

fn bad_request() -> Response {
    json_response(
        400,
        &json!({"reason": "invalid", "message": "The request was not valid."}),
    )
}

fn empty(status: u16) -> Response {
    with_no_store(
        StatusCode::from_u16(status)
            .unwrap_or(StatusCode::NO_CONTENT)
            .into_response(),
    )
}

/// `URLSearchParams(query).get(name)`.
pub(crate) fn param(query: Option<&str>, name: &str) -> Option<String> {
    url::form_urlencoded::parse(query.unwrap_or_default().as_bytes())
        .find(|(key, _)| key == name)
        .map(|(_, value)| value.into_owned())
}

fn cookie(headers: &HeaderMap, name: &str) -> Option<String> {
    headers
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(';'))
        .filter_map(|pair| pair.trim().split_once('='))
        .find(|(key, _)| *key == name)
        .map(|(_, value)| {
            let value = value.trim().trim_matches('"');
            url::form_urlencoded::parse(format!("v={value}").as_bytes())
                .next()
                .map_or_else(|| value.to_owned(), |(_, v)| v.into_owned())
        })
}

/// The session for the share the request names in `?share=`.
fn session_for(headers: &HeaderMap, share_id: Option<&str>) -> String {
    share_id
        .and_then(|share| cookie(headers, &format!("t3_guest_{share}")))
        .unwrap_or_default()
}

fn query_and_session(request: &Request) -> (Option<String>, String) {
    let query = request.uri().query().map(str::to_owned);
    let share = param(query.as_deref(), "share");
    let session = session_for(request.headers(), share.as_deref());
    (query, session)
}

/// `TrimmedNonEmptyString` decoding: the JS-trimmed text, refused when blank.
fn trimmed(value: &Value) -> Option<String> {
    use crate::orchestration::search::js;
    let text = value.as_str()?;
    Some(js::string(js::trim(&js::u16s(text))))
}

fn breaks_name(c: char) -> bool {
    c.is_control()
        || matches!(
            c,
            '\u{2028}' | '\u{2029}' | '\u{061C}' | '\u{200E}' | '\u{200F}' | '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}'
        )
}

async fn read_body(request: Request, limit: usize) -> Result<Bytes, Access> {
    let declared = request
        .headers()
        .get(header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse::<f64>().ok())
        .unwrap_or(0.0);
    #[allow(clippy::cast_precision_loss)]
    if declared > limit as f64 {
        return Err(Access::TooLarge);
    }
    axum::body::to_bytes(request.into_body(), limit)
        .await
        .map_err(|_| Access::TooLarge)
}

async fn read_json(request: Request) -> Result<Option<Value>, Access> {
    let bytes = read_body(request, JSON_MAX_BODY_BYTES).await?;
    Ok(serde_json::from_slice(&bytes).ok())
}

async fn redeem(State(state): State<SharedState>, request: Request) -> Response {
    let Ok(Some(body)) = read_json(request).await else {
        return bad_request();
    };
    let (Some(credential), Some(name)) = (trimmed(&body["credential"]), trimmed(&body["name"]))
    else {
        return bad_request();
    };
    if credential.is_empty()
        || name.is_empty()
        || name.encode_utf16().count() > super::GUEST_NAME_MAX_LENGTH
        || name.chars().any(breaks_name)
    {
        return bad_request();
    }
    match super::redeem(&state, &credential, &name).await {
        Ok((token, share_id)) => {
            let mut response = empty(204);
            let cookie = format!(
                "t3_guest_{share_id}={token}; Max-Age={}; Path={PREFIX}; HttpOnly; Secure; SameSite=Strict",
                super::GUEST_SHARE_TTL_MS / 1000
            );
            if let Ok(value) = HeaderValue::from_str(&cookie) {
                response.headers_mut().insert(header::SET_COOKIE, value);
            }
            response
        }
        Err(error) => error_response(error),
    }
}

async fn session(State(state): State<SharedState>, request: Request) -> Response {
    let (_, session) = query_and_session(&request);
    match super::check(&state, &session).await {
        Ok(()) => empty(204),
        Err(error) => error_response(error),
    }
}

/// `GuestSubmitRequest`: the share id and the trimmed text, at most 4000 characters.
fn decode_submit(share: &Value, text: &Value) -> Option<(String, String)> {
    let share = trimmed(share).filter(|s| !s.is_empty())?;
    let text = trimmed(text)?;
    (text.encode_utf16().count() <= super::GUEST_MESSAGE_MAX_LENGTH).then_some((share, text))
}

/// A message as JSON (text only), or as multipart form data with `file` parts.
async fn read_submission(
    request: Request,
) -> Result<Option<(String, String, Vec<Upload>)>, Access> {
    let content_type = request
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default()
        .to_owned();
    if !content_type.starts_with("multipart/form-data") {
        let Some(body) = read_json(request).await? else {
            return Ok(None);
        };
        return Ok(decode_submit(&body["shareId"], &body["text"]).map(|(s, t)| (s, t, Vec::new())));
    }
    let Some(boundary) = multipart_boundary(&content_type) else {
        return Err(Access::Rejected);
    };
    let bytes = axum::body::to_bytes(request.into_body(), MULTIPART_MAX_BYTES)
        .await
        .map_err(|_| Access::TooLarge)?;
    let parts = parse_multipart(&bytes, &boundary).ok_or(Access::Rejected)?;
    if parts.len() > super::uploads::GUEST_MESSAGE_MAX_ATTACHMENTS + 4 {
        return Err(Access::TooManyFiles);
    }
    let mut share = Value::Null;
    let mut text = Value::Null;
    let mut uploads = Vec::new();
    for part in parts {
        match (part.name.as_str(), part.filename) {
            ("file", Some(filename)) => {
                if part.body.len() > super::uploads::GUEST_MESSAGE_MAX_ATTACHMENT_BYTES {
                    return Err(Access::TooLarge);
                }
                uploads.push(Upload {
                    name: filename,
                    content_type: part.content_type.unwrap_or_default(),
                    bytes: part.body,
                });
            }
            (_, Some(_)) => {}
            ("shareId", None) => share = json!(String::from_utf8_lossy(&part.body)),
            ("text", None) => text = json!(String::from_utf8_lossy(&part.body)),
            _ => {}
        }
    }
    // Form data sends every line break as CRLF; the textarea gave the guest LF.
    let text = if text.is_null() {
        json!("")
    } else {
        json!(text.as_str().unwrap_or_default().replace("\r\n", "\n"))
    };
    Ok(decode_submit(&share, &text).map(|(s, t)| (s, t, uploads)))
}

fn multipart_boundary(content_type: &str) -> Option<String> {
    content_type.split(';').skip(1).find_map(|param| {
        let (key, value) = param.trim().split_once('=')?;
        key.eq_ignore_ascii_case("boundary")
            .then(|| value.trim_matches('"').to_owned())
    })
}

struct Part {
    name: String,
    filename: Option<String>,
    content_type: Option<String>,
    body: Vec<u8>,
}

fn find(haystack: &[u8], needle: &[u8], from: usize) -> Option<usize> {
    haystack
        .get(from..)?
        .windows(needle.len())
        .position(|w| w == needle)
        .map(|p| p + from)
}

fn disposition_param(header: &str, key: &str) -> Option<String> {
    header.split(';').skip(1).find_map(|param| {
        let (k, v) = param.trim().split_once('=')?;
        k.trim()
            .eq_ignore_ascii_case(key)
            .then(|| v.trim().trim_matches('"').to_owned())
    })
}

/// A plain `multipart/form-data` reader: parts split on the boundary, each with its headers.
fn parse_multipart(body: &[u8], boundary: &str) -> Option<Vec<Part>> {
    let delimiter = format!("--{boundary}");
    let mut position = find(body, delimiter.as_bytes(), 0)? + delimiter.len();
    let mut parts = Vec::new();
    loop {
        if body.get(position..position + 2) == Some(b"--") {
            return Some(parts);
        }
        if body.get(position..position + 2) == Some(b"\r\n") {
            position += 2;
        }
        let headers_end = find(body, b"\r\n\r\n", position)?;
        let headers = String::from_utf8_lossy(&body[position..headers_end]).into_owned();
        let content_start = headers_end + 4;
        let next = find(body, format!("\r\n{delimiter}").as_bytes(), content_start)?;
        let mut name = None;
        let mut filename = None;
        let mut content_type = None;
        for line in headers.split("\r\n") {
            let Some((key, value)) = line.split_once(':') else {
                continue;
            };
            if key.trim().eq_ignore_ascii_case("content-disposition") {
                name = disposition_param(value, "name");
                filename = disposition_param(value, "filename");
            } else if key.trim().eq_ignore_ascii_case("content-type") {
                content_type = Some(value.trim().to_owned());
            }
        }
        parts.push(Part {
            name: name?,
            filename,
            content_type,
            body: body[content_start..next].to_vec(),
        });
        position = next + 2 + delimiter.len();
    }
}

async fn messages(State(state): State<SharedState>, request: Request) -> Response {
    let query = request.uri().query().map(str::to_owned);
    let share = param(query.as_deref(), "share");
    let session = session_for(request.headers(), share.as_deref());
    // The session is checked before the body is read, so only a guest can make the server parse
    // and store up to 10 MB.
    if let Err(error) = super::check(&state, &session).await {
        return error_response(error);
    }
    let submission = match read_submission(request).await {
        Ok(submission) => submission,
        Err(error) => return error_response(error),
    };
    let Some((share_id, text, uploads)) = submission else {
        return bad_request();
    };
    if Some(share_id.as_str()) != share.as_deref() {
        return bad_request();
    }
    match super::submit(&state, &session, &share_id, &text, &uploads).await {
        Ok(()) => empty(204),
        Err(error) => error_response(error),
    }
}

pub(crate) fn sse_frame(value: &Value) -> Bytes {
    Bytes::from(format!("data: {value}\n\n"))
}

pub(crate) fn event_stream(rx: tokio::sync::mpsc::Receiver<Bytes>) -> Response {
    let body = Body::from_stream(futures_util::stream::unfold(rx, |mut rx| async move {
        rx.recv()
            .await
            .map(|frame| (Ok::<_, std::convert::Infallible>(frame), rx))
    }));
    let mut response = (StatusCode::OK, body).into_response();
    let headers = response.headers_mut();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/event-stream"),
    );
    headers.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("no-store, no-transform"),
    );
    headers.insert("x-accel-buffering", HeaderValue::from_static("no"));
    response
}

fn file_text_free(projection: &mut Value) {
    if let Some(items) = projection["turnItems"].as_array_mut() {
        items.iter_mut().for_each(super::without_file_text);
    }
    if let Some(rows) = projection["visibleTurnItems"].as_array_mut() {
        for row in rows {
            if let Some(item) = row.get_mut("item") {
                super::without_file_text(item);
            }
        }
    }
}

/// `boundedSnapshotResponseFields`: the opening snapshot, bounded to the newest turns, with the
/// compactions the page opted into.
fn opening_snapshot(
    projection: &Value,
    sequence: i64,
    query: Option<&str>,
    share_id: &str,
) -> Value {
    bounded_snapshot(projection, sequence, query, |rows| {
        super::remember_sent(share_id, rows.iter().map(|row| &row["item"]));
    })
}

/// The snapshot item of a stream whose reader takes a bounded one. `sent` sees its visible rows
/// before `dedupeBodies` blanks matching assistant reply text on the wire.
pub(crate) fn bounded_snapshot(
    projection: &Value,
    sequence: i64,
    query: Option<&str>,
    sent: impl FnOnce(&[Value]),
) -> Value {
    let flag = |name: &str| param(query, name).as_deref() == Some("1");
    let bounded = super::paging::bounded_projection(projection, sequence);
    sent(
        bounded.projection["visibleTurnItems"]
            .as_array()
            .map_or(&[][..], Vec::as_slice),
    );
    let mut projection = bounded.projection;
    if flag("dedupeBodies") {
        super::compact::dedupe_bodies(&mut projection);
    }
    let omitted = flag("compactTurnItems") && super::compact::omit_local_visible(&mut projection);
    let mut snapshot = json!({
        "kind": "snapshot",
        "snapshotSequence": sequence,
        "projection": projection,
        "historyCursor": bounded.history_cursor,
        "hasMoreHistory": bounded.has_more_history,
        "latestLocalTurnOrdinal": bounded.latest_local_turn_ordinal,
    });
    if omitted {
        snapshot["turnItemsOmitLocalVisible"] = json!(true);
    }
    if flag("compactIds") {
        snapshot["idTable"] = json!(true);
        snapshot = super::compact::encode_id_table(snapshot, Some("projection"));
    }
    snapshot
}

/// Sends one live thread item as guest frames: the item, then the share's view when it changed.
async fn send_live(
    tx: &tokio::sync::mpsc::Sender<Bytes>,
    item: Value,
    share: &str,
    view_of: &impl Fn(&Value) -> Option<Value>,
) -> bool {
    let event = item["event"].clone();
    let mut shown = item;
    if event["type"] == json!("turn-item.updated") {
        super::remember_sent(share, [&event["payload"]]);
        super::without_file_text(&mut shown["event"]["payload"]);
    }
    if tx
        .send(sse_frame(&json!({"type": "thread", "item": shown})))
        .await
        .is_err()
    {
        return false;
    }
    match super::thread_of(&event).and_then(view_of) {
        Some(view) => tx
            .send(sse_frame(&json!({"type": "view", "view": view})))
            .await
            .is_ok(),
        None => true,
    }
}

async fn stream(State(state): State<SharedState>, request: Request) -> Response {
    let (query, session) = query_and_session(&request);
    let authorized = match super::authorize(&state, &session, false).await {
        Ok(authorized) => authorized,
        Err(error) => return error_response(error),
    };
    let thread_id = str_field(&authorized.thread, "id")
        .unwrap_or_default()
        .to_owned();
    let share_id = str_field(&authorized.share, "id")
        .unwrap_or_default()
        .to_owned();
    let share_host = str_field(&authorized.share, "host")
        .unwrap_or_default()
        .to_owned();
    let expires_at = str_field(&authorized.share, "expiresAt")
        .and_then(crate::time::parse_iso)
        .unwrap_or_default();
    let published = state.orchestrator.engine.subscribe();
    let read_id = thread_id.clone();
    let snapshot = state
        .read(move |connection| {
            let mut snapshot =
                crate::orchestration::thread::read_thread_snapshot(connection, &read_id).ok();
            if let Some(snapshot) = &mut snapshot {
                let presented = crate::orchestration::shell::presented_run(connection, &read_id)?;
                super::paging::snapshot_window(&mut snapshot.projection, presented.as_deref());
            }
            Ok(snapshot)
        })
        .await
        .ok()
        .flatten();
    let Some(snapshot) = snapshot else {
        return error_response(Access::Inactive);
    };
    let thread = &snapshot.projection["thread"];
    // The share can end between authorize and this read; the live tail starts after it.
    if thread["guestShare"]["id"].as_str() != Some(share_id.as_str())
        || !thread["archivedAt"].is_null()
        || !thread["deletedAt"].is_null()
    {
        return error_response(Access::Inactive);
    }
    // Read once; a provider configured mid-share shows after the guest reconnects.
    let providers = state.orchestrator.providers.status.providers();
    let view_of = move |thread: &Value| {
        super::share_view(
            thread,
            &super::thread_model(&thread["modelSelection"], &providers),
        )
    };
    let Some(initial_view) = view_of(thread) else {
        return error_response(Access::Inactive);
    };
    let mut projection = snapshot.projection;
    file_text_free(&mut projection);
    super::open_stream(&share_id);
    let opening = [
        json!({"type": "view", "view": initial_view}),
        json!({"type": "thread", "item": opening_snapshot(
            &projection,
            snapshot.snapshot_sequence,
            query.as_deref(),
            &share_id,
        )}),
    ];
    let (tx, rx) = tokio::sync::mpsc::channel::<Bytes>(64);
    let mut live =
        crate::orchestration::live::thread(published, thread_id, snapshot.snapshot_sequence);
    tokio::spawn(async move {
        let share = share_id.clone();
        let task = async {
            // The heartbeat's first tick goes out at once, between the view and the snapshot.
            for frame in [
                sse_frame(&opening[0]),
                Bytes::from_static(b": ping\n\n"),
                sse_frame(&opening[1]),
            ] {
                if tx.send(frame).await.is_err() {
                    return;
                }
            }
            let until_expiry = Duration::from_millis(
                u64::try_from(expires_at - crate::time::now_ms()).unwrap_or(0),
            );
            let expiry = tokio::time::sleep(until_expiry);
            tokio::pin!(expiry);
            let mut heartbeat = tokio::time::interval_at(
                tokio::time::Instant::now() + HEARTBEAT_INTERVAL,
                HEARTBEAT_INTERVAL,
            );
            let mut recheck = tokio::time::interval_at(
                tokio::time::Instant::now() + ACCESS_RECHECK_INTERVAL,
                ACCESS_RECHECK_INTERVAL,
            );
            let ended = json!({"type": "ended"});
            let mut coalescer = super::coalesce::Coalescer::default();
            let mut window: Option<tokio::time::Instant> = None;
            loop {
                tokio::select! {
                    batch = live.recv() => {
                        let Some(batch) = batch else { return };
                        for item in batch {
                            // What waits goes out before `ended`.
                            if super::ends_share(&item["event"], &share) {
                                for held in coalescer.take() {
                                    if !send_live(&tx, held, &share, &view_of).await {
                                        return;
                                    }
                                }
                                let _ = tx.send(sse_frame(&ended)).await;
                                return;
                            }
                            match coalescer.offer(item) {
                                super::coalesce::Offer::Held(starts) => {
                                    if starts {
                                        window = Some(tokio::time::Instant::now() + super::coalesce::WINDOW);
                                    }
                                }
                                super::coalesce::Offer::Flush(items) => {
                                    window = None;
                                    for held in items {
                                        if !send_live(&tx, held, &share, &view_of).await {
                                            return;
                                        }
                                    }
                                }
                            }
                        }
                    }
                    () = async { tokio::time::sleep_until(window.unwrap_or_else(tokio::time::Instant::now)).await }, if window.is_some() => {
                        window = None;
                        for held in coalescer.take() {
                            if !send_live(&tx, held, &share, &view_of).await {
                                return;
                            }
                        }
                    }
                    () = &mut expiry => {
                        let _ = tx.send(sse_frame(&ended)).await;
                        return;
                    }
                    _ = heartbeat.tick() => {
                        if tx.send(Bytes::from_static(b": ping\n\n")).await.is_err() {
                            return;
                        }
                    }
                    // Unlinking T3 Connect or turning the beta off closes it quietly.
                    _ = recheck.tick() => {
                        let host = crate::host::connect_tunnel::hostname().await;
                        if host.as_deref() != Some(share_host.as_str()) || !super::sharing_enabled(&state) {
                            return;
                        }
                    }
                    () = tx.closed() => return,
                }
            }
        };
        task.await;
        super::close_stream(&share);
    });
    event_stream(rx)
}

async fn item(State(state): State<SharedState>, request: Request) -> Response {
    let (query, session) = query_and_session(&request);
    let Some(item_id) = param(query.as_deref(), "item").filter(|i| !i.is_empty()) else {
        return bad_request();
    };
    match super::item(&state, &session, &item_id).await {
        Ok(body) => json_response(200, &body),
        Err(error) => error_response(error),
    }
}

async fn history(State(state): State<SharedState>, request: Request) -> Response {
    let (query, session) = query_and_session(&request);
    let Some(cursor) = param(query.as_deref(), "cursor").filter(|c| !c.is_empty()) else {
        return bad_request();
    };
    let compact_ids = param(query.as_deref(), "compactIds").as_deref() == Some("1");
    match super::history(&state, &session, &cursor, compact_ids).await {
        Ok(body) => json_response(200, &body),
        Err(error) => error_response(error),
    }
}

/// `commandOutput`: the hub's frames for the command row, until the command settles, the share
/// ends or expires, or the session stops passing its checks.
async fn command_output(State(state): State<SharedState>, request: Request) -> Response {
    let (query, session) = query_and_session(&request);
    let Some(item_id) = param(query.as_deref(), "item").filter(|i| !i.is_empty()) else {
        return bad_request();
    };
    let published = state.orchestrator.engine.subscribe();
    let (item, share, thread) = match super::command_item(&state, &session, &item_id).await {
        Ok(found) => found,
        Err(error) => return error_response(error),
    };
    let share_id = str_field(&share, "id").unwrap_or_default().to_owned();
    let expires_at = str_field(&share, "expiresAt")
        .and_then(crate::time::parse_iso)
        .unwrap_or_default();
    let mut share_events = crate::orchestration::live::thread(
        published,
        str_field(&thread, "id").unwrap_or_default().to_owned(),
        0,
    );
    let providers = &state.orchestrator.providers;
    let (mut frames, _exit) = providers.command_output.subscribe(
        providers.engine().clone(),
        str_field(&item, "threadId").unwrap_or_default().to_owned(),
        str_field(&item, "id").unwrap_or_default().to_owned(),
    );
    let (tx, rx) = tokio::sync::mpsc::channel::<Bytes>(64);
    tokio::spawn(async move {
        let expiry = tokio::time::sleep(Duration::from_millis(
            u64::try_from(expires_at - crate::time::now_ms()).unwrap_or(0),
        ));
        tokio::pin!(expiry);
        let mut heartbeat = tokio::time::interval_at(
            tokio::time::Instant::now() + HEARTBEAT_INTERVAL,
            HEARTBEAT_INTERVAL,
        );
        let mut recheck = tokio::time::interval_at(
            tokio::time::Instant::now() + ACCESS_RECHECK_INTERVAL,
            ACCESS_RECHECK_INTERVAL,
        );
        loop {
            tokio::select! {
                batch = frames.recv() => {
                    let Some(batch) = batch else { return };
                    for frame in batch {
                        if tx.send(sse_frame(&frame)).await.is_err() {
                            return;
                        }
                    }
                }
                batch = share_events.recv() => {
                    let Some(batch) = batch else { return };
                    if batch.iter().any(|item| super::ends_share(&item["event"], &share_id)) {
                        return;
                    }
                }
                () = &mut expiry => return,
                _ = heartbeat.tick() => {
                    if tx.send(Bytes::from_static(b": ping\n\n")).await.is_err() {
                        return;
                    }
                }
                _ = recheck.tick() => {
                    if super::authorize(&state, &session, false).await.is_err() {
                        return;
                    }
                }
                () = tx.closed() => return,
            }
        }
    });
    event_stream(rx)
}

/// `downloadContentDisposition`.
fn download_disposition(file_name: &str) -> String {
    let sanitized: String = file_name
        .chars()
        .map(|c| {
            if c.is_control() || c == '"' || c == '\\' {
                '_'
            } else {
                c
            }
        })
        .collect();
    let ascii: String = sanitized
        .chars()
        .map(|c| if (' '..='~').contains(&c) { c } else { '_' })
        .collect();
    if ascii == sanitized {
        return format!("attachment; filename=\"{ascii}\"");
    }
    let mut extended = String::new();
    for byte in sanitized.bytes() {
        if byte.is_ascii_alphanumeric() || b"-_.!~".contains(&byte) {
            extended.push(byte as char);
        } else {
            extended.push_str(&format!("%{byte:02X}"));
        }
    }
    format!("attachment; filename=\"{ascii}\"; filename*=UTF-8''{extended}")
}

fn file_response(path: &std::path::Path, headers: &[(&'static str, String)]) -> Response {
    let Ok(bytes) = std::fs::read(path) else {
        return empty(500);
    };
    let mut response = (StatusCode::OK, bytes).into_response();
    for (name, value) in headers {
        if let Ok(value) = HeaderValue::from_str(value) {
            response.headers_mut().insert(*name, value);
        }
    }
    response
}

const FILE_CSP: &str = "default-src 'none'; sandbox";

async fn render(State(state): State<SharedState>, request: Request) -> Response {
    let (query, session) = query_and_session(&request);
    let Some(item_id) = param(query.as_deref(), "item").filter(|i| !i.is_empty()) else {
        return bad_request();
    };
    match super::render(&state, &session, &item_id).await {
        Ok(path) => file_response(
            &path,
            &[
                ("content-type", "text/html; charset=utf-8".into()),
                ("cache-control", "no-store".into()),
                ("x-content-type-options", "nosniff".into()),
                // The asset route's sandbox: the page gets an opaque origin, so its scripts
                // cannot act as the guest.
                (
                    "content-security-policy",
                    "sandbox allow-scripts allow-forms allow-popups allow-downloads".into(),
                ),
            ],
        ),
        Err(error) => error_response(error),
    }
}

async fn attachment(State(state): State<SharedState>, request: Request) -> Response {
    let (query, session) = query_and_session(&request);
    let Some(id) = param(query.as_deref(), "id").filter(|i| !i.is_empty()) else {
        return bad_request();
    };
    match super::attachment(&state, &session, &id).await {
        Ok((path, attachment)) => {
            let mime = str_field(&attachment, "mimeType")
                .unwrap_or_default()
                .to_lowercase();
            let image = str_field(&attachment, "type") == Some("image")
                && ["image/gif", "image/jpeg", "image/png", "image/webp"].contains(&mime.as_str());
            let mut headers = vec![
                ("cache-control", "no-store".to_owned()),
                ("x-content-type-options", "nosniff".to_owned()),
                ("content-security-policy", FILE_CSP.to_owned()),
            ];
            if image {
                headers.push((
                    "content-type",
                    str_field(&attachment, "mimeType")
                        .unwrap_or_default()
                        .to_owned(),
                ));
            } else {
                headers.push(("content-type", "application/octet-stream".to_owned()));
                headers.push((
                    "content-disposition",
                    download_disposition(str_field(&attachment, "name").unwrap_or_default()),
                ));
            }
            file_response(&path, &headers)
        }
        Err(error) => error_response(error),
    }
}

async fn media(State(state): State<SharedState>, request: Request) -> Response {
    let (query, session) = query_and_session(&request);
    let Some(path) = param(query.as_deref(), "path").filter(|p| !p.is_empty()) else {
        return bad_request();
    };
    match super::media(&state, &session, &path).await {
        Ok((path, mime)) => file_response(
            &path,
            &[
                ("cache-control", "no-store".to_owned()),
                ("x-content-type-options", "nosniff".to_owned()),
                ("content-security-policy", FILE_CSP.to_owned()),
                ("content-type", mime.to_owned()),
            ],
        ),
        Err(error) => error_response(error),
    }
}
