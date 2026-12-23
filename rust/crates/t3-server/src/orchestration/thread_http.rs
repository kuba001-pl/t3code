//! A thread over HTTP (`orchestration-v2/http.ts`): its whole snapshot, the window a client opens
//! with, older pages from the window's cursor, and the transcript it copies to another machine.

use std::collections::HashMap;
use std::fmt::Write as _;

use axum::Router;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};

use super::thread::{ThreadReadError, read_thread_snapshot, read_thread_transcript};
use super::thread_stream::read_window;
use super::wire_compact::compact_history_page;
use crate::SharedState;
use crate::guest::compact::{Compactions, bounded_snapshot, dedupe_history_page, encode_id_table};
use crate::guest::folding::Fold;
use crate::guest::paging::{PageRequest, Window, bounded_projection, decode_cursor};
use crate::host::assets::serve::matches_if_none_match;
use crate::http::{
    internal_error, json_response, not_found, orchestration_reader, request_invalid,
};

type Params = Query<HashMap<String, String>>;

pub fn routes() -> Router<SharedState> {
    Router::new()
        .route("/api/orchestration/threads/{thread_id}", get(snapshot))
        .route(
            "/api/orchestration/threads/{thread_id}/transcript",
            get(transcript),
        )
        .route(
            "/api/orchestration/threads/{thread_id}/bounded",
            get(bounded),
        )
        .route(
            "/api/orchestration/threads/{thread_id}/history",
            get(history),
        )
}

fn failed(error: &ThreadReadError, reason: &str) -> Response {
    match error {
        ThreadReadError::NotFound(_) => not_found("thread_not_found"),
        error => internal_error(reason, error),
    }
}

async fn snapshot(
    State(state): State<SharedState>,
    headers: HeaderMap,
    Path(thread_id): Path<String>,
) -> Response {
    if let Err(refusal) = orchestration_reader(&state, &headers).await {
        return refusal;
    }
    let read = state
        .read(move |connection| Ok(read_thread_snapshot(connection, &thread_id)))
        .await
        .map_err(ThreadReadError::from)
        .and_then(|inner| inner);
    match read {
        Ok(snapshot) => json_response(
            StatusCode::OK,
            json!({
                "snapshotSequence": snapshot.snapshot_sequence,
                "projection": snapshot.projection,
            }),
        ),
        Err(error) => failed(&error, "orchestration_thread_snapshot_failed"),
    }
}

async fn transcript(
    State(state): State<SharedState>,
    headers: HeaderMap,
    Path(thread_id): Path<String>,
) -> Response {
    if let Err(refusal) = orchestration_reader(&state, &headers).await {
        return refusal;
    }
    let read = state
        .read(move |connection| Ok(read_thread_transcript(connection, &thread_id)))
        .await
        .map_err(ThreadReadError::from)
        .and_then(|inner| inner);
    match read {
        Ok(Some(transcript)) => json_response(StatusCode::OK, transcript),
        Ok(None) => request_invalid("thread_transcript_too_large"),
        Err(error) => failed(&error, "orchestration_thread_snapshot_failed"),
    }
}

/// The folding a request opts into with `deferWork` and `deferTurns`.
fn fold_of(query: &HashMap<String, String>) -> Option<Fold> {
    let asked = |key: &str| query.get(key).is_some_and(|value| value == "1");
    asked("deferWork").then(|| {
        if asked("deferTurns") {
            Fold::Turn
        } else {
            Fold::Work
        }
    })
}

async fn bounded(
    State(state): State<SharedState>,
    headers: HeaderMap,
    Path(thread_id): Path<String>,
    Query(query): Params,
) -> Response {
    if let Err(refusal) = orchestration_reader(&state, &headers).await {
        return refusal;
    }
    let asked = |key: &str| query.get(key).is_some_and(|value| value == "1");
    let window = Window::owner(asked("pruneOffWindowMessages"));
    let fold = fold_of(&query);
    let compactions = Compactions {
        bodies: asked("compactItemBodies"),
        dedupe: asked("dedupeBodies"),
        turn_items: asked("compactTurnItems"),
        ids: asked("compactIds"),
    };
    let read = state
        .read(move |connection| {
            let mut snapshot = match read_thread_snapshot(connection, &thread_id) {
                Ok(snapshot) => snapshot,
                Err(error) => return Ok(Err(error)),
            };
            read_window(
                connection,
                &thread_id,
                &mut snapshot.projection,
                window,
                fold,
            )?;
            let sequence = snapshot.snapshot_sequence;
            let bounded = bounded_projection(&snapshot.projection, sequence, window.prune_messages);
            Ok(Ok(bounded_snapshot(bounded, sequence, compactions)))
        })
        .await
        .map_err(ThreadReadError::from)
        .and_then(|inner| inner);
    let mut answer = match read {
        Ok(snapshot) => encode_id_table(snapshot, Some("projection")),
        Err(error) => return failed(&error, "orchestration_thread_bounded_snapshot_failed"),
    };
    if let Some(answer) = answer.as_object_mut() {
        answer.shift_remove("kind");
    }
    let body = answer.to_string();
    let mut etag = String::from("W/\"tbs-");
    for byte in &Sha256::digest(&body)[..16] {
        let _ = write!(etag, "{byte:02x}");
    }
    etag.push('"');
    let held = headers
        .get(header::IF_NONE_MATCH)
        .and_then(|value| value.to_str().ok());
    let mut response = if matches_if_none_match(held, Some(&etag)) {
        let mut response = StatusCode::NOT_MODIFIED.into_response();
        response
            .headers_mut()
            .insert(header::VARY, HeaderValue::from_static("Accept-Encoding"));
        response
    } else {
        ([(header::CONTENT_TYPE, "application/json")], body).into_response()
    };
    let headers = response.headers_mut();
    if let Ok(etag) = HeaderValue::from_str(&etag) {
        headers.insert(header::ETAG, etag);
    }
    headers.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("private, no-cache"),
    );
    response
}

async fn history(
    State(state): State<SharedState>,
    headers: HeaderMap,
    Path(thread_id): Path<String>,
    Query(query): Params,
) -> Response {
    if let Err(refusal) = orchestration_reader(&state, &headers).await {
        return refusal;
    }
    let trimmed = |key: &str| match query.get(key).map(|value| value.trim()) {
        Some("") => Err(()),
        value => Ok(value.map(str::to_owned)),
    };
    let (Ok(Some(cursor)), Ok(through)) = (trimmed("cursor"), trimmed("throughEntryId")) else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    let view = query.get("view").map(String::as_str);
    if !matches!(view, None | Some("conversation" | "activity" | "work")) {
        return StatusCode::BAD_REQUEST.into_response();
    }
    let Some(cursor) = decode_cursor(&cursor) else {
        return request_invalid("invalid_history_cursor");
    };
    let asked = |key: &str| query.get(key).is_some_and(|value| value == "1");
    let (detach, conversation) = (asked("detach"), view == Some("conversation"));
    // Only a client that shows folds can hold a gap, so its pages fold work without asking.
    let fold = match fold_of(&query) {
        Some(Fold::Turn) if conversation => Some(Fold::Work),
        None if detach => Some(Fold::Work),
        fold => fold,
    };
    let request = PageRequest {
        through,
        detach,
        conversation,
        fold,
        work: view == Some("work"),
    };
    let mut page: Value =
        match crate::guest::read_history_page(&state, &thread_id, &cursor, &request).await {
            Ok(Some(page)) => page,
            Ok(None) => {
                return internal_error(
                    "orchestration_thread_history_failed",
                    "Invalid thread history cursor.",
                );
            }
            Err(error) => return failed(&error, "orchestration_thread_history_failed"),
        };
    if asked("compactItemBodies") {
        compact_history_page(&mut page);
    }
    if asked("dedupeBodies") {
        dedupe_history_page(&mut page);
    }
    if asked("compactIds") {
        page["idTable"] = json!(true);
        page = encode_id_table(page, None);
    }
    json_response(StatusCode::OK, page)
}
