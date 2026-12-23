//! `/api/projects` and `/api/projects/mutate` (`apps/server/src/project/http.ts`).

use axum::Router;
use axum::body::Bytes;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::Response;
use axum::routing::{get, post};
use futures_util::StreamExt as _;
use serde_json::{Value, json};

use crate::SharedState;
use crate::http::{
    authenticate, denied, internal_error, json_response, request_invalid, schema_error,
    scope_required,
};
use crate::orchestration::runtime::{ProjectFailure, read_project_row};

pub fn routes() -> Router<SharedState> {
    Router::new()
        .route("/api/projects", get(snapshot))
        .route("/api/projects/mutate", post(mutate))
}

/// `ProjectService.snapshot`: the live projects, oldest first.
pub(crate) async fn read_snapshot(state: &SharedState) -> rusqlite::Result<Value> {
    let rows = state
        .read(|connection| {
            let mut statement = connection.prepare(
                "SELECT project_id FROM projection_projects WHERE deleted_at IS NULL
                 ORDER BY created_at ASC, project_id ASC",
            )?;
            let ids: Vec<String> = statement
                .query_map([], |row| row.get(0))?
                .collect::<Result<_, _>>()?;
            ids.iter()
                .filter_map(|id| read_project_row(connection, id).transpose())
                .collect::<Result<Vec<Value>, _>>()
        })
        .await?;
    let projects: Vec<Value> = futures_util::stream::iter(rows)
        .map(|row| {
            let id = row["projectId"].as_str().unwrap_or_default();
            crate::workspace::folder_sync::sync(&state.orchestrator.engine, id);
            crate::mcp::tools::project::hydrate(row)
        })
        .buffered(8)
        .collect()
        .await;
    Ok(json!({"projects": projects, "updatedAt": crate::time::now_iso()}))
}

async fn snapshot(State(state): State<SharedState>, headers: HeaderMap) -> Response {
    let session = match authenticate(&state, &headers).await {
        Ok(session) => session,
        Err(failure) => return denied(&headers, failure),
    };
    if !session.has_scope("orchestration:read") {
        return scope_required("orchestration:read");
    }
    match read_snapshot(&state).await {
        Ok(snapshot) => json_response(StatusCode::OK, snapshot),
        Err(error) => internal_error("project_snapshot_failed", error),
    }
}

async fn mutate(State(state): State<SharedState>, headers: HeaderMap, body: Bytes) -> Response {
    let session = match authenticate(&state, &headers).await {
        Ok(session) => session,
        Err(failure) => return denied(&headers, failure),
    };
    let payload = serde_json::from_slice::<Value>(&body).ok();
    let Some(Ok(Value::Object(input))) =
        payload.map(|payload| crate::host::settings_schema::decode_project_mutation(&payload))
    else {
        return schema_error();
    };
    let scripts = input.contains_key("scripts").then_some("settings:write");
    for scope in ["orchestration:operate"].into_iter().chain(scripts) {
        if !session.has_scope(scope) {
            return scope_required(scope);
        }
    }
    match crate::rpc::run_project_mutation(&state, &input).await {
        Ok(project) => json_response(StatusCode::OK, project),
        Err(ProjectFailure::NotEmpty(_)) => request_invalid("project_not_empty"),
        Err(
            ProjectFailure::NotFound | ProjectFailure::Conflict { .. } | ProjectFailure::Invalid(_),
        ) => request_invalid("invalid_command"),
        Err(failure) => {
            let id = input["projectId"].as_str().unwrap_or_default();
            let cause = failure.cause(id).unwrap_or_default();
            let message = failure.message();
            internal_error("project_mutation_failed", format!("{message} {cause}"))
        }
    }
}
