//! What an environment serves of its threads to the environments linked to it
//! (`linkThreadHttp.ts`): the owner's thread subscription with a bounded snapshot, older turns
//! and item detail, signed in with the link's own session as on `/mcp`.

use axum::body::Bytes;
use axum::extract::{Request, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use serde_json::{Value, json};
use tokio::time::{Instant, interval_at, sleep_until};

use crate::SharedState;
use crate::guest::coalesce::{Coalescer, Offer, WINDOW};
use crate::guest::http::{
    ACCESS_RECHECK_INTERVAL, HEARTBEAT_INTERVAL, bounded_snapshot, event_stream, param, sse_frame,
};
use crate::mcp::{authenticate_client, with_link_expiry};
use crate::orchestration::thread::{read_thread_snapshot, read_turn_item};

pub const STREAM_ROUTE: &str = "/api/links/thread/stream";
pub const HISTORY_ROUTE: &str = "/api/links/thread/history";
pub const ITEM_ROUTE: &str = "/api/links/thread/item";

pub fn routes() -> axum::Router<SharedState> {
    axum::Router::new()
        .route(STREAM_ROUTE, get(stream))
        .route(HISTORY_ROUTE, get(history))
        .route(ITEM_ROUTE, get(item))
}

fn json_answer(status: u16, body: &Value) -> Response {
    let mut response = (
        StatusCode::from_u16(status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR),
        axum::Json(body),
    )
        .into_response();
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

fn refusal(status: u16, error: &str) -> Response {
    json_answer(status, &json!({"error": error}))
}

struct Admitted {
    thread_id: String,
    query: Option<String>,
    headers: HeaderMap,
    link_expires_at: Option<i64>,
}

/// Admits a peer link's session, as `/mcp` does: no browser origin, the link's own bearer, and no
/// managed policy turning links off here. Every access level may read, as each reads through
/// `/mcp`.
async fn admit(state: &SharedState, request: Request) -> Result<Admitted, Response> {
    let headers = request.headers().clone();
    let query = request.uri().query().map(str::to_owned);
    drop(request);
    if headers.contains_key(header::ORIGIN) {
        return Err(refusal(403, "origin_not_allowed"));
    }
    // Verifying renews the link's session, as each `/mcp` call does.
    let Ok(client) = authenticate_client(state, &headers).await else {
        return Err(refusal(401, "unauthorized"));
    };
    if !client.linked {
        return Err(refusal(403, "not_a_link_session"));
    }
    if crate::host::managed_policy::links_disabled().is_some() {
        return Err(refusal(403, "linked_environments_off"));
    }
    let Some(thread_id) = param(query.as_deref(), "thread").filter(|id| !id.is_empty()) else {
        return Err(refusal(400, "invalid_request"));
    };
    match crate::mcp::tools::access::shell(state, &thread_id).await {
        Err(_) => Err(refusal(500, "thread_read_failed")),
        Ok(None) => Err(refusal(404, "thread_not_found")),
        Ok(Some(_)) => Ok(Admitted {
            thread_id,
            query,
            headers,
            link_expires_at: client.link_expires_at,
        }),
    }
}

async fn stream(State(state): State<SharedState>, request: Request) -> Response {
    let admitted = match admit(&state, request).await {
        Ok(admitted) => admitted,
        Err(response) => return response,
    };
    let thread_id = admitted.thread_id;
    let published = state.orchestrator.engine.subscribe();
    let read_id = thread_id.clone();
    let snapshot = state
        .read(move |connection| {
            let Ok(mut snapshot) = read_thread_snapshot(connection, &read_id) else {
                return Ok(None);
            };
            let presented = crate::orchestration::shell::presented_run(connection, &read_id)?;
            crate::guest::paging::snapshot_window(
                &mut snapshot.projection,
                presented.as_deref(),
                crate::guest::paging::Window::SHARED,
                None,
            );
            Ok(Some(snapshot))
        })
        .await;
    let Ok(Some(snapshot)) = snapshot else {
        return refusal(500, "thread_read_failed");
    };
    let sequence = snapshot.snapshot_sequence;
    let opening = bounded_snapshot(
        &snapshot.projection,
        sequence,
        admitted.query.as_deref(),
        |_| {},
    );
    let mut live = crate::orchestration::live::thread(published, thread_id, sequence);
    let (tx, rx) = tokio::sync::mpsc::channel::<Bytes>(64);
    let headers = admitted.headers;
    tokio::spawn(async move {
        for frame in [Bytes::from_static(b": ping\n\n"), sse_frame(&opening)] {
            if tx.send(frame).await.is_err() {
                return;
            }
        }
        let mut heartbeat = interval_at(Instant::now() + HEARTBEAT_INTERVAL, HEARTBEAT_INTERVAL);
        let mut recheck = interval_at(
            Instant::now() + ACCESS_RECHECK_INTERVAL,
            ACCESS_RECHECK_INTERVAL,
        );
        let mut coalescer = Coalescer::default();
        let mut window: Option<Instant> = None;
        loop {
            let ready = tokio::select! {
                batch = live.recv() => {
                    let Some(batch) = batch else { return };
                    let mut ready = Vec::new();
                    for item in batch {
                        match coalescer.offer(item) {
                            Offer::Held(true) => window = Some(Instant::now() + WINDOW),
                            Offer::Held(false) => {}
                            Offer::Flush(items) => {
                                window = None;
                                ready.extend(items);
                            }
                        }
                    }
                    ready
                }
                () = async { sleep_until(window.unwrap_or_else(Instant::now)).await }, if window.is_some() => {
                    window = None;
                    coalescer.take()
                }
                _ = heartbeat.tick() => {
                    if tx.send(Bytes::from_static(b": ping\n\n")).await.is_err() {
                        return;
                    }
                    continue;
                }
                // An open stream ends soon after its link is revoked here.
                _ = recheck.tick() => {
                    if authenticate_client(&state, &headers).await.is_err() {
                        return;
                    }
                    continue;
                }
                () = tx.closed() => return,
            };
            for item in ready {
                if tx.send(sse_frame(&item)).await.is_err() {
                    return;
                }
            }
        }
    });
    with_link_expiry(event_stream(rx), admitted.link_expires_at)
}

async fn history(State(state): State<SharedState>, request: Request) -> Response {
    let admitted = match admit(&state, request).await {
        Ok(admitted) => admitted,
        Err(response) => return response,
    };
    let query = admitted.query.as_deref();
    let Some(cursor) = param(query, "cursor").filter(|cursor| !cursor.is_empty()) else {
        return refusal(400, "invalid_request");
    };
    let page = crate::guest::history_page(&state, &admitted.thread_id, &cursor).await;
    let Some(mut page) = page else {
        return refusal(500, "thread_read_failed");
    };
    if param(query, "compactIds").as_deref() == Some("1") {
        page["idTable"] = json!(true);
        page = crate::guest::compact::encode_id_table(page, None);
    }
    with_link_expiry(json_answer(200, &page), admitted.link_expires_at)
}

async fn item(State(state): State<SharedState>, request: Request) -> Response {
    let admitted = match admit(&state, request).await {
        Ok(admitted) => admitted,
        Err(response) => return response,
    };
    let Some(item_id) = param(admitted.query.as_deref(), "item").filter(|item| !item.is_empty())
    else {
        return refusal(400, "invalid_request");
    };
    let thread_id = admitted.thread_id;
    match state
        .read(move |connection| read_turn_item(connection, &thread_id, &item_id))
        .await
    {
        Ok(body) => with_link_expiry(json_answer(200, &body), admitted.link_expires_at),
        Err(_) => refusal(500, "thread_read_failed"),
    }
}
