//! `/api/connect/*` for clients of this environment and `/api/t3-connect/*` for the relay
//! (`cloud/http.ts`).

use axum::Router;
use axum::body::Bytes;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::Response;
use axum::routing::{get, post};
use serde_json::{Value, json};

use super::ConnectError;
use super::config::text;
use super::link::{LinkProofRequest, RelayConfig};
use super::relay::Rejection;
use crate::SharedState;
use crate::auth::Session;
use crate::http::{authenticate, denied, json_response, no_store, schema_error, scope_required};

const READ: &str = "relay:read";
const WRITE: &str = "relay:write";
const CONFIGURE: &str = "relay:configure";

pub fn routes() -> Router<SharedState> {
    Router::new()
        .route("/api/connect/link-proof", post(link_proof))
        .route("/api/connect/relay-config", post(relay_config))
        .route("/api/connect/link-state", get(link_state))
        .route("/api/connect/reachability", post(check_reachability))
        .route("/api/connect/unlink", post(unlink))
        .route("/api/connect/preferences", post(preferences))
        .route(
            "/api/connect/live-activity-preference",
            post(live_activity_preference),
        )
        .route("/api/t3-connect/health", post(health))
        .route("/api/t3-connect/mint-credential", post(mint_credential))
}

fn failure(error: &ConnectError) -> Response {
    let (status, tag) = match error {
        ConnectError::BadRequest(_) => (StatusCode::BAD_REQUEST, "BadRequest"),
        ConnectError::Unauthorized(_) => (StatusCode::UNAUTHORIZED, "Unauthorized"),
        ConnectError::Conflict(_) => (StatusCode::CONFLICT, "Conflict"),
        ConnectError::Policy(_) => (StatusCode::FORBIDDEN, "Forbidden"),
        ConnectError::Relay(error) => match error.rejection {
            Rejection::Unauthorized => (StatusCode::UNAUTHORIZED, "Unauthorized"),
            Rejection::Forbidden => (StatusCode::FORBIDDEN, "Forbidden"),
            Rejection::Rejected => (StatusCode::BAD_REQUEST, "BadRequest"),
            Rejection::Unavailable => (StatusCode::INTERNAL_SERVER_ERROR, "InternalServer"),
        },
        ConnectError::Unavailable { status, .. } => {
            return json_response(
                StatusCode::SERVICE_UNAVAILABLE,
                json!({
                    "_tag": "EnvironmentCloudEndpointUnavailableError",
                    "message": error.to_string(),
                    "endpointRuntimeStatus": status.encode(),
                }),
            );
        }
        ConnectError::Internal { cause, .. } => {
            eprintln!("{error} {}", cause.as_deref().unwrap_or_default());
            (StatusCode::INTERNAL_SERVER_ERROR, "InternalServer")
        }
        ConnectError::Token(_) | ConnectError::Secret(_) => {
            (StatusCode::INTERNAL_SERVER_ERROR, "InternalServer")
        }
    };
    json_response(
        status,
        json!({
            "_tag": format!("EnvironmentHttp{tag}Error"),
            "message": error.to_string(),
        }),
    )
}

fn answer(result: Result<Value, ConnectError>) -> Response {
    match result {
        Ok(body) => json_response(StatusCode::OK, body),
        Err(error) => failure(&error),
    }
}

/// An answer that holds a credential, or a proof as good as one.
fn answer_credential(result: Result<Value, ConnectError>) -> Response {
    match result {
        Ok(body) => no_store(json_response(StatusCode::OK, body)),
        Err(error) => failure(&error),
    }
}

/// Node looks at the session, then at the body, then at the session's permissions.
async fn admit<T>(
    state: &SharedState,
    headers: &HeaderMap,
    scope: &str,
    payload: impl FnOnce() -> Option<T>,
) -> Result<(Session, T), Response> {
    let session = authenticate(state, headers)
        .await
        .map_err(|failure| denied(headers, failure))?;
    let payload = payload().ok_or_else(schema_error)?;
    if session.has_scope(scope) {
        Ok((session, payload))
    } else {
        Err(scope_required(scope))
    }
}

fn parse(body: &Bytes) -> Option<Value> {
    serde_json::from_slice(body).ok()
}

async fn link_proof(State(state): State<SharedState>, headers: HeaderMap, body: Bytes) -> Response {
    let payload = || LinkProofRequest::decode(&parse(&body)?);
    let request = match admit(&state, &headers, CONFIGURE, payload).await {
        Ok((_, request)) => request,
        Err(refused) => return refused,
    };
    answer_credential(state.connect.link_proof(&state, &request).map(Value::from))
}

async fn relay_config(
    State(state): State<SharedState>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let payload = || RelayConfig::decode(&parse(&body)?);
    let link = match admit(&state, &headers, CONFIGURE, payload).await {
        Ok((_, link)) => link,
        Err(refused) => return refused,
    };
    answer(state.connect.apply_config(&state, &link).await)
}

async fn link_state(State(state): State<SharedState>, headers: HeaderMap) -> Response {
    let session = match admit(&state, &headers, READ, || Some(())).await {
        Ok((session, ())) => session,
        Err(refused) => return refused,
    };
    // Linking writes the relay's preferences as well, so configuring alone cannot finish it.
    let linkable = session.has_scope(CONFIGURE) && session.has_scope(WRITE);
    answer(state.connect.link_state().await.map(|mut link| {
        link["linkableHere"] = json!(linkable);
        link
    }))
}

async fn check_reachability(State(state): State<SharedState>, headers: HeaderMap) -> Response {
    match admit(&state, &headers, READ, || Some(())).await {
        Ok(_) => json_response(
            StatusCode::OK,
            super::reachability::check(&state.connect).await,
        ),
        Err(refused) => refused,
    }
}

async fn unlink(State(state): State<SharedState>, headers: HeaderMap) -> Response {
    match admit(&state, &headers, WRITE, || Some(())).await {
        Ok(_) => answer(state.connect.unlink(&state).await),
        Err(refused) => refused,
    }
}

async fn preferences(
    State(state): State<SharedState>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let payload = || {
        let body = parse(&body)?;
        let hold = match body.get("holdWebhooksWhileOffline") {
            None => None,
            Some(hold) => Some(hold.as_bool()?),
        };
        Some((body["publishAgentActivity"].as_bool()?, hold))
    };
    let (publish, hold) = match admit(&state, &headers, WRITE, payload).await {
        Ok((_, wanted)) => wanted,
        Err(refused) => return refused,
    };
    // On its own, so that a client that goes away cannot leave it half done.
    let update = tokio::spawn(async move {
        let connect = &state.connect;
        connect.update_preferences(&state, publish, hold).await
    });
    answer(update.await.expect("preference update panicked"))
}

async fn live_activity_preference(
    State(state): State<SharedState>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let payload = || parse(&body)?["liveActivitiesEnabled"].as_bool();
    match admit(&state, &headers, WRITE, payload).await {
        Ok((_, enabled)) => answer(state.connect.update_live_activity(&state, enabled).await),
        Err(refused) => refused,
    }
}

/// The relay's requests carry no session; their proof is what admits them.
fn proof(body: &Bytes) -> Option<String> {
    text(&parse(body)?["proof"])
}

async fn health(State(state): State<SharedState>, body: Bytes) -> Response {
    match proof(&body) {
        Some(proof) => answer_credential(state.connect.answer_health(&state, &proof)),
        None => schema_error(),
    }
}

async fn mint_credential(State(state): State<SharedState>, body: Bytes) -> Response {
    match proof(&body) {
        Some(proof) => answer_credential(state.connect.mint_credential(&state, &proof).await),
        None => schema_error(),
    }
}
