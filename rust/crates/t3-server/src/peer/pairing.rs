//! Pairing through a link (`PeerClientPairing.ts`, `peer/http.ts`): the linked side mints a
//! one-time code for a client of the environment that links to it, and the linking side asks.

use axum::body::Bytes;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse as _, Response};
use serde_json::{Value, json};

use super::{CLIENT_NAME_PREFIX, LinkError};
use crate::SharedState;
use crate::auth::{self, Session};
use crate::host::managed_policy;
use crate::mcp::ClientRefusal;
use crate::time;

/// Long enough for the client to reach the linked environment and redeem it, and no longer.
const CLIENT_PAIRING_TTL_MS: i64 = 3 * 60_000;
const CLIENT_LABEL_MAX: usize = 80;
const ROUTE: &str = "/api/peer-link/client-pairing";

pub fn routes() -> axum::Router<SharedState> {
    axum::Router::new().route(ROUTE, axum::routing::post(client_pairing))
}

fn answer(status: StatusCode, body: Value) -> Response {
    (
        status,
        [
            (header::CACHE_CONTROL, "no-store"),
            (header::PRAGMA, "no-cache"),
        ],
        axum::Json(body),
    )
        .into_response()
}

fn error(status: StatusCode, tag: &str, message: impl Into<String>) -> Response {
    answer(status, json!({"_tag": tag, "message": message.into()}))
}

fn forbidden(message: impl Into<String>) -> Response {
    error(
        StatusCode::FORBIDDEN,
        "EnvironmentHttpForbiddenError",
        message,
    )
}

/// `PeerLinkClientPairingRequest`.
struct Request {
    scopes: Vec<String>,
    client_label: String,
    link_access: Option<String>,
}

fn decode(body: &Value) -> Option<Request> {
    let scopes = body["scopes"]
        .as_array()?
        .iter()
        .map(|scope| {
            scope
                .as_str()
                .filter(|scope| auth::is_grant_scope(scope))
                .map(str::to_owned)
        })
        .collect::<Option<Vec<_>>>()?;
    let client_label = body["clientLabel"].as_str()?.trim();
    let link_access = match body.get("link") {
        None => None,
        Some(link) => Some(
            link["access"]
                .as_str()
                .filter(|access| super::rpc::ACCESS_LEVELS.contains(access))?
                .to_owned(),
        ),
    };
    (!client_label.is_empty()).then(|| Request {
        scopes,
        client_label: client_label.to_owned(),
        link_access,
    })
}

/// The linked side: a link's own session asks for a code for one of its clients, or for another
/// link. No tool offers this, so no agent's tool list can hold it.
async fn client_pairing(
    State(state): State<SharedState>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let payload = match crate::mcp_oauth::read_json_payload(&headers, &body) {
        Ok(payload) => payload,
        Err(refused) => return refused,
    };
    let Some(request) = decode(&payload) else {
        return crate::mcp_oauth::schema_error();
    };
    if headers.contains_key(header::ORIGIN) {
        return forbidden("This route does not accept browser requests.");
    }
    let caller = match crate::mcp::authenticate_client(&state, &headers).await {
        Ok(caller) => caller,
        Err(ClientRefusal::Credential) => {
            return error(
                StatusCode::UNAUTHORIZED,
                "EnvironmentHttpUnauthorizedError",
                "Only a linked environment's session is accepted here.",
            );
        }
        Err(ClientRefusal::Unavailable) => {
            return error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "EnvironmentHttpInternalServerError",
                "The session could not be checked.",
            );
        }
    };
    if let Some(disabled) = managed_policy::links_disabled() {
        return forbidden(disabled);
    }
    // A full-access link's agents could already mint a code from a shell here. Any lower link
    // would gain more than it holds, as would one an administrator's ceiling holds below it.
    let held_down =
        managed_policy::runtime_mode_ceiling().is_some_and(|(_, ceiling)| ceiling != "full-access");
    if !caller.linked || caller.access != "full-access" || held_down {
        return forbidden("Only a full-access link may pair a client here.");
    }
    let via = caller
        .label
        .strip_prefix(CLIENT_NAME_PREFIX)
        .unwrap_or(&caller.label)
        .to_owned();
    // Never more than the client holds where it asked, nor more than a pairing code grants.
    let scopes: Vec<String> = auth::standard_scopes()
        .into_iter()
        .filter(|scope| request.scopes.contains(scope))
        .collect();
    if request.link_access.is_none() && scopes.is_empty() {
        return forbidden("The client holds no access a pairing could carry.");
    }
    if let Some(refused) = managed_policy::pairing_refusal() {
        return forbidden(refused);
    }
    let inner = state.clone();
    let issued = state
        .write(move |connection| match &request.link_access {
            Some(access) => auth::create_mcp_approval_code(
                connection,
                &crate::mcp_oauth::mcp_client_scopes(access)
                    .into_iter()
                    .map(str::to_owned)
                    .collect::<Vec<_>>(),
                access,
                None,
                Some(&format!("Link · via {via}")),
                auth::PAIRING_TTL_MS,
                None,
            ),
            None => {
                let label: String = request
                    .client_label
                    .chars()
                    .take(CLIENT_LABEL_MAX)
                    .collect();
                inner.auth.create_pairing_link(
                    connection,
                    &scopes,
                    "one-time-token",
                    Some(&format!("{label} · via {via}")),
                    CLIENT_PAIRING_TTL_MS,
                    None,
                )
            }
        })
        .await;
    match issued {
        Ok(link) => answer(
            StatusCode::OK,
            json!({
                "credential": link.credential,
                "expiresAt": time::format_iso(link.expires_at_ms),
            }),
        ),
        Err(cause) => {
            eprintln!("peer: could not mint a client pairing for a linked environment: {cause}");
            error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "EnvironmentHttpInternalServerError",
                "The pairing could not be created.",
            )
        }
    }
}

/// The linking side: gets a client of this environment a code for one it links to, or with
/// `link_access` a code to link another environment there with.
pub async fn request(
    state: &SharedState,
    session: &Session,
    environment_id: &str,
    link_access: Option<&str>,
) -> Result<Value, LinkError> {
    if let Some(disabled) = managed_policy::links_disabled() {
        return Err(LinkError::new("disabled", disabled));
    }
    let Some(link) = super::get(state, environment_id).await? else {
        return Err(LinkError::new(
            "unknown_link",
            "This environment is no longer linked to that one.",
        ));
    };
    if link.expired() {
        return Err(super::expired(&link.label));
    }
    let unsupported = |reason: &str, label: &str| {
        json!({
            "type": "unsupported",
            "environmentId": link.environment_id,
            "label": label,
            "urls": link.urls,
            "reason": reason,
        })
    };
    // The linked environment refuses this too; asking would only spend a round trip.
    if link.access != "full-access" {
        return Ok(unsupported("link_access", &link.label));
    }
    let Ok(peer) = super::resolve(state, environment_id).await else {
        return Ok(unsupported("unreachable", &link.label));
    };
    let label = peer.link.label.as_str();
    // A version from before link codes would pair the client instead.
    if peer.capabilities["linkClientPairing"] != true
        || (link_access.is_some() && peer.capabilities["linkPairingForLink"] != true)
    {
        return Ok(unsupported("version", label));
    }
    let client_label = crate::workflow_host::client_label(state, &session.session_id).await;
    let payload = match link_access {
        None => json!({"scopes": session.scopes, "clientLabel": client_label}),
        Some(access) => {
            json!({"scopes": [], "clientLabel": client_label, "link": {"access": access}})
        }
    };
    let response = super::http()
        .post(format!("{}{ROUTE}", peer.url))
        .bearer_auth(&peer.token)
        .timeout(super::probe_timeout(&peer.url))
        .json(&payload)
        .send()
        .await;
    let Ok(response) = response else {
        return Ok(unsupported("unreachable", label));
    };
    // A status the endpoint does not declare is no answer from T3 Code; a declared refusal is.
    let status = response.status().as_u16();
    let body = response.json::<Value>().await.unwrap_or(Value::Null);
    Ok(match status {
        200 if body["credential"].is_string() && body["expiresAt"].is_string() => json!({
            "type": "credential",
            "environmentId": link.environment_id,
            "label": label,
            "urls": link.urls,
            "credential": body["credential"],
            "expiresAt": body["expiresAt"],
        }),
        200 | 400 | 401 | 403 | 500 => unsupported("refused", label),
        _ => unsupported("unreachable", label),
    })
}
