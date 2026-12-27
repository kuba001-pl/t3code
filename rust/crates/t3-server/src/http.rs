//! HTTP routes (`packages/contracts/src/environmentHttp.ts`): discovery, auth/pairing, the shell
//! snapshot, the `/ws` upgrade, and CORS as `apps/server/src/http.ts` applies it.

use std::collections::HashMap;
use std::net::SocketAddr;

use axum::Router;
use axum::body::Body;
use axum::extract::{ConnectInfo, Path, Query, Request, State};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use futures_util::StreamExt as _;
use serde_json::{Value, json};

use crate::auth::{
    self, ConsumeFailure, CredentialFailure, Session, SessionMethod, client_metadata, trace_id,
};
use crate::host::access;
use crate::orchestration::shell_wire::{self, Compact};
use crate::orchestration::{shell_stream, shell_trim};
use crate::{SharedState, time};

pub fn router(state: SharedState) -> Router {
    // Node's router knows a path only under its own methods, and names none of them. Axum adds
    // `allow` outside every layer of the inner router.
    let log_requests = state.config.log_requests;
    let router = Router::new()
        .fallback_service(api(state))
        .layer(middleware::map_response(|mut response: Response| async {
            if response.status() != StatusCode::METHOD_NOT_ALLOWED {
                response.headers_mut().remove(header::ALLOW);
            }
            response
        }))
        .layer(middleware::from_fn(loose_path))
        .layer(middleware::from_fn(crate::dpop::stamp_target));
    if log_requests {
        router.layer(middleware::from_fn(crate::request_log::log))
    } else {
        router
    }
}

/// Effect's router reads `/api/projects/` and `//api/projects` as `/api/projects`. What the app's
/// own files answer keeps the path it was asked for.
async fn loose_path(mut request: Request, next: Next) -> Response {
    const ROUTES: [&str; 5] = ["/api/", "/oauth/", "/.well-known/", "/mcp", "/ws"];
    let path = request.uri().path();
    if path.contains("//") || path.ends_with('/') {
        let segments: Vec<&str> = path.split('/').filter(|part| !part.is_empty()).collect();
        let plain = format!("/{}", segments.join("/"));
        if ROUTES.iter().any(|prefix| plain.starts_with(prefix)) {
            let target = match request.uri().query() {
                Some(query) => format!("{plain}?{query}"),
                None => plain,
            };
            let mut parts = request.uri().clone().into_parts();
            if let Ok(target) = target.parse() {
                parts.path_and_query = Some(target);
                if let Ok(uri) = axum::http::Uri::from_parts(parts) {
                    *request.uri_mut() = uri;
                }
            }
        }
    }
    next.run(request).await
}

fn api(state: SharedState) -> Router {
    Router::new()
        .route("/.well-known/t3/environment", get(environment))
        .route("/.well-known/t3/desktop-readiness", get(desktop_readiness))
        .route("/api/auth/session", get(auth_session))
        .route("/api/auth/browser-session", post(browser_session))
        .route("/oauth/token", post(oauth_token))
        .route("/api/auth/websocket-ticket", post(websocket_ticket))
        .route(
            "/api/auth/websocket-ticket/{use}",
            post(websocket_ticket_for_use),
        )
        .route("/api/auth/pairing-token", post(pairing_token))
        .route("/api/auth/pairing-links/revoke", post(revoke_pairing_link))
        .route("/api/auth/clients/revoke", post(revoke_client))
        .route(
            "/api/auth/clients/revoke-others",
            post(revoke_other_clients),
        )
        .route(
            "/api/auth/connect-devices/approve",
            post(approve_connect_device),
        )
        .route(
            "/api/auth/connect-devices/revoke",
            post(revoke_connect_device),
        )
        .route("/api/orchestration/shell", get(orchestration_shell))
        .merge(crate::orchestration::thread_http::routes())
        .route("/api/pull-requests/diff", post(pull_request_diff))
        .route(
            "/api/hooks/{hook_id}/{token}",
            axum::routing::any(webhook).layer(axum::extract::DefaultBodyLimit::disable()),
        )
        .route("/ws", get(crate::ws::upgrade))
        .merge(crate::device::http::routes())
        .merge(crate::mcp::routes())
        .merge(crate::host::mcp_relay::routes())
        .merge(crate::mcp_oauth::routes())
        .merge(crate::cloud::http::routes())
        .merge(crate::peer::pairing::routes())
        .merge(crate::peer::serve::routes())
        .merge(crate::host::assets::routes())
        .merge(crate::host::preview_tunnel::routes())
        .merge(crate::host::server_browser::stream::routes())
        .merge(crate::guest::http::routes())
        .merge(crate::observability::routes())
        .merge(crate::project_http::routes())
        .merge(crate::speech::http::routes())
        .fallback(crate::static_app::handle)
        .method_not_allowed_fallback(crate::static_app::handle)
        .layer(middleware::from_fn_with_state(state.clone(), cors))
        .layer(middleware::from_fn(crate::http_compression::compress))
        .with_state(state)
}

pub(crate) fn json_response(status: StatusCode, body: Value) -> Response {
    (status, axum::Json(body)).into_response()
}

pub(crate) fn no_store(mut response: Response) -> Response {
    let headers = response.headers_mut();
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    headers.insert(header::PRAGMA, HeaderValue::from_static("no-cache"));
    response
}

pub fn auth_failure(failure: CredentialFailure) -> Response {
    if failure == CredentialFailure::Unavailable {
        return internal_error("internal_error", "The credential could not be checked.");
    }
    json_response(StatusCode::UNAUTHORIZED, failure.body())
}

fn dpop_challenge(mut response: Response) -> Response {
    if response.status() == StatusCode::UNAUTHORIZED {
        response
            .headers_mut()
            .insert(header::WWW_AUTHENTICATE, HeaderValue::from_static("DPoP"));
    }
    response
}

/// `appendDpopChallengeOnUnauthorized`: an API route's refusal tells a DPoP client to sign again.
pub(crate) fn denied(headers: &HeaderMap, failure: CredentialFailure) -> Response {
    let response = auth_failure(failure);
    let signed = auth::header(headers, "authorization")
        .and_then(|value| value.get(..5))
        .is_some_and(|scheme| scheme.eq_ignore_ascii_case("dpop "));
    if signed {
        dpop_challenge(response)
    } else {
        response
    }
}

pub(crate) fn request_invalid(reason: &str) -> Response {
    json_response(
        StatusCode::BAD_REQUEST,
        json!({"_tag": "EnvironmentRequestInvalidError", "code": "invalid_request", "reason": reason, "traceId": trace_id()}),
    )
}

/// A refusal of a route that is not traced: it names no trace.
pub(crate) async fn untraced(response: Response) -> Response {
    let (parts, body) = response.into_parts();
    let body = axum::body::to_bytes(body, usize::MAX)
        .await
        .unwrap_or_default();
    let mut body: Value = serde_json::from_slice(&body).unwrap_or_default();
    body["traceId"] = json!("unavailable");
    json_response(parts.status, body)
}

/// What Effect's HttpApi answers for a request that fails its schema.
/// `HttpApiSchemaError`: Effect's HTTP API answers a request it cannot decode with an empty 400.
/// The HTTP API's content-type dispatch: a missing type reads as JSON, anything the endpoint
/// doesn't take is a 415.
pub(crate) fn unsupported_media(headers: &HeaderMap, wanted: &str) -> Option<Response> {
    let media = auth::header(headers, "content-type").unwrap_or("application/json");
    let media = media.split(';').next().unwrap_or_default().trim();
    let media = media.to_ascii_lowercase();
    (media != wanted).then(|| {
        (
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            [(header::CONTENT_TYPE, "text/plain")],
            format!("Unsupported content-type: {media}"),
        )
            .into_response()
    })
}

pub(crate) fn schema_error() -> Response {
    StatusCode::BAD_REQUEST.into_response()
}

pub(crate) fn scope_required(scope: &str) -> Response {
    json_response(
        StatusCode::FORBIDDEN,
        json!({
            "_tag": "EnvironmentScopeRequiredError",
            "code": "insufficient_scope",
            "requiredScope": auth::legacy_parent(scope),
            "requiredPermission": scope,
            "traceId": trace_id(),
        }),
    )
}

pub(crate) fn not_found(reason: &str) -> Response {
    json_response(
        StatusCode::NOT_FOUND,
        json!({"_tag": "EnvironmentResourceNotFoundError", "code": "not_found", "reason": reason, "traceId": trace_id()}),
    )
}

pub(crate) fn internal_error(reason: &str, detail: impl std::fmt::Display) -> Response {
    eprintln!("{reason}: {detail}");
    json_response(
        StatusCode::INTERNAL_SERVER_ERROR,
        json!({"_tag": "EnvironmentInternalError", "code": "internal_error", "reason": reason, "traceId": trace_id()}),
    )
}

pub(crate) async fn authenticate(
    state: &SharedState,
    headers: &HeaderMap,
) -> Result<Session, CredentialFailure> {
    let headers = headers.clone();
    let inner = state.clone();
    state
        .read(move |connection| Ok(inner.auth.authenticate(connection, &headers)))
        .await
        .unwrap_or(Err(CredentialFailure::Unavailable))
}

/// `authenticateMediaRequest`: `<img>` and WebSockets cannot set headers, so media routes also
/// take a short-lived `wsTicket`.
pub(crate) async fn authenticate_media(
    state: &SharedState,
    headers: &HeaderMap,
    query: &HashMap<String, String>,
    scope: &str,
) -> Result<Session, Response> {
    let (inner, headers, query) = (state.clone(), headers.clone(), query.clone());
    let session = state
        .read(move |connection| {
            Ok(inner
                .auth
                .authenticate_upgrade(connection, &headers, &query, "media"))
        })
        .await
        .unwrap_or(Err(CredentialFailure::Unavailable))
        .map_err(auth_failure)?;
    if session.has_scope(scope) {
        Ok(session)
    } else {
        Err(scope_required(scope))
    }
}

/// `awaitInvalidation`: completes once `session` may no longer hold a connection open. Changes
/// made here wake it at once; the timer covers expiry and other processes, such as the CLI.
pub(crate) async fn session_ended(state: SharedState, session: Session) {
    const RECHECK: std::time::Duration = std::time::Duration::from_secs(15);
    let mut changes = state.auth.access_changes.subscribe();
    let mut chain = vec![session.session_id.clone()];
    loop {
        let (inner, current) = (state.clone(), session.clone());
        let live = state
            .read(move |connection| {
                let live = inner.auth.socket_is_live(connection, &current, &mut chain);
                Ok(live.then_some(chain))
            })
            .await;
        let Ok(Some(used)) = live else { return };
        chain = used;
        let _ = tokio::time::timeout(RECHECK, changes.changed()).await;
    }
}

async fn environment(State(state): State<SharedState>) -> Response {
    json_response(StatusCode::OK, state.descriptor())
}

/// `WEBHOOK_MAX_BODY_BYTES`.
const WEBHOOK_MAX_BODY: usize = 1024 * 1024;

fn hook_response(status: u16, body: Value, outcome: &str) -> Response {
    let mut response = json_response(
        StatusCode::from_u16(status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR),
        body,
    );
    if let Ok(outcome) = HeaderValue::from_str(outcome) {
        response.headers_mut().insert("x-t3-hook-outcome", outcome);
    }
    response
}

/// Reads the rest of a refused body: closing the connection while the sender still writes would
/// lose it the answer.
fn discard(mut rest: axum::body::BodyDataStream) {
    tokio::spawn(async move { while let Some(Ok(_)) = rest.next().await {} });
}

/// `webhookRoute.ts`: the hooks of scheduled tasks and workflows. The signature is checked over
/// the exact body bytes.
async fn webhook(
    State(state): State<SharedState>,
    Path((hook_id, token)): Path<(String, String)>,
    request: Request,
) -> Response {
    let (parts, body) = request.into_parts();
    // Node's router knows no other method here, so those answer as an unknown path (and without
    // the `allow` header axum adds to a method router's refusals).
    if !matches!(
        parts.method,
        Method::GET | Method::HEAD | Method::POST | Method::PUT | Method::PATCH
    ) {
        return StatusCode::NOT_FOUND.into_response();
    }
    // The router answers HEAD with the GET route; link checkers probe with HEAD.
    if parts.method == Method::HEAD {
        let mut response = hook_response(
            405,
            json!({"error": "method_not_allowed"}),
            "method_not_allowed",
        );
        response.headers_mut().insert(
            header::ALLOW,
            HeaderValue::from_static("GET, POST, PUT, PATCH"),
        );
        return response;
    }
    let length = parts
        .headers
        .get(header::CONTENT_LENGTH)
        .and_then(|length| length.to_str().ok()?.parse::<usize>().ok());
    let mut stream = body.into_data_stream();
    if length.is_some_and(|length| length > WEBHOOK_MAX_BODY) {
        discard(stream);
        return hook_response(413, json!({"error": "body_too_large"}), "body_too_large");
    }
    let mut body = Vec::new();
    while let Some(chunk) = stream.next().await {
        let unreadable = match chunk {
            Ok(chunk) if body.len() + chunk.len() <= WEBHOOK_MAX_BODY => {
                body.extend_from_slice(&chunk);
                false
            }
            _ => true,
        };
        if unreadable {
            discard(stream);
            return hook_response(
                413,
                json!({"error": "body_too_large_or_unreadable"}),
                "body_too_large",
            );
        }
    }
    let mut headers = serde_json::Map::new();
    for name in parts.headers.keys() {
        // Senders do not use cookies, so what a run reads carries none.
        if name == header::COOKIE {
            continue;
        }
        let values: Vec<String> = parts
            .headers
            .get_all(name)
            .iter()
            .map(|value| value.as_bytes().iter().map(|byte| *byte as char).collect())
            .collect();
        headers.insert(name.as_str().to_owned(), json!(values.join(", ")));
    }
    let query = parts.uri.query().unwrap_or_default().to_owned();
    let relay = crate::scheduled_tasks::webhook::verify_relay_delivery(
        &state.config.secrets_dir(),
        &state.environment_id,
        &headers,
        &hook_id,
    );
    if !hook_id.starts_with("wf-") {
        use crate::scheduled_tasks::{webhook, webhook_template::WebhookRequest};
        let answer = webhook::trigger(
            &state,
            webhook::Delivery {
                token,
                request: WebhookRequest {
                    method: parts.method.as_str().to_owned(),
                    path: format!(
                        "/api/hooks/{}",
                        crate::mcp::tools::threads::uri_component(&hook_id)
                    ),
                    query,
                    headers,
                    body_text: encoding_rs::UTF_8
                        .decode_with_bom_removal(&body)
                        .0
                        .into_owned(),
                },
                hook_id,
                body,
                relay,
            },
        )
        .await;
        return hook_response(answer.status, answer.body, answer.outcome);
    }
    if crate::host::managed_policy::capability_denial("webhookTasks").is_some() {
        return hook_response(
            403,
            json!({"error": "blocked_by_policy"}),
            "blocked_by_policy",
        );
    }
    let mut delivery = json!({
        "hookId": hook_id,
        "token": token,
        "request": {
            "method": parts.method.as_str(),
            "headers": headers,
            "query": query,
            "body": encoding_rs::UTF_8.decode_with_bom_removal(&body).0,
        },
    });
    if let Some(relay) = relay {
        delivery["deliveryId"] = json!(format!("relay:{}", relay.id));
    }
    let answer = crate::workflows::deliver_hook(&state, &delivery).await;
    let status = answer["status"].as_u64().unwrap_or(500) as u16;
    let mut response = hook_response(
        status,
        answer["body"].clone(),
        answer["outcome"].as_str().unwrap_or("error"),
    );
    if status == 429 {
        response
            .headers_mut()
            .insert(header::RETRY_AFTER, HeaderValue::from_static("60"));
    }
    response
}

async fn auth_session(State(state): State<SharedState>, headers: HeaderMap) -> Response {
    match authenticate(&state, &headers).await {
        Ok(session) => {
            let (scopes, permissions) = auth::scope_response(&session.scopes);
            json_response(
                StatusCode::OK,
                json!({
                    "authenticated": true,
                    "auth": state.auth.descriptor,
                    "scopes": scopes,
                    "permissions": permissions,
                    "sessionMethod": session.method,
                    "sessionId": session.session_id,
                    "expiresAt": time::format_iso(session.expires_at_ms),
                }),
            )
        }
        Err(_) => json_response(
            StatusCode::OK,
            json!({"authenticated": false, "auth": state.auth.descriptor}),
        ),
    }
}

fn is_https(headers: &HeaderMap) -> bool {
    auth::header(headers, "x-forwarded-proto")
        .is_some_and(|proto| proto.eq_ignore_ascii_case("https"))
}

/// Cookie attributes as the TS server sets them (`auth/http.ts:221-227`).
fn session_cookie(name: &str, token: &str, expires_at_ms: i64, secure: bool) -> String {
    format!(
        "{name}={}; Path=/; Expires={}; HttpOnly{}; SameSite=Lax",
        auth::encode_uri_component(token),
        http_date(expires_at_ms),
        if secure { "; Secure" } else { "" }
    )
}

/// `Date.prototype.toUTCString()`: `Sat, 12 Dec 2026 13:00:12 GMT`.
fn http_date(ms: i64) -> String {
    const DAYS: [&str; 7] = ["Thu", "Fri", "Sat", "Sun", "Mon", "Tue", "Wed"];
    const MONTHS: [&str; 12] = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    let iso = time::format_iso(ms);
    let weekday = DAYS[usize::try_from(ms.div_euclid(86_400_000).rem_euclid(7)).unwrap_or(0)];
    let month: usize = iso[5..7].parse().unwrap_or(1);
    format!(
        "{weekday}, {} {} {} {} GMT",
        &iso[8..10],
        MONTHS[month - 1],
        &iso[0..4],
        &iso[11..19]
    )
}

async fn browser_session(
    State(state): State<SharedState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Response {
    let Some(credential) = serde_json::from_slice::<Value>(&body)
        .ok()
        .and_then(|body| body.get("credential")?.as_str().map(str::to_owned))
    else {
        return schema_error();
    };
    let previous = authenticate(&state, &headers)
        .await
        .ok()
        .filter(|session| session.method == SessionMethod::BrowserCookie.as_str());
    let client = client_metadata(&headers, Some(peer.ip()), None, None, None);
    let inner = state.clone();
    let result = state
        .write(move |connection| {
            let grant =
                match inner
                    .auth
                    .consume_pairing_credential(connection, &credential, None, None)
                {
                    Ok(grant) => grant,
                    Err(failure) => return Ok(Err(failure)),
                };
            if let Some(previous) = previous {
                connection.execute(
                    "UPDATE auth_sessions SET revoked_at = ?1 WHERE session_id = ?2 AND method = ?3
                       AND revoked_at IS NULL AND expires_at > ?1",
                    rusqlite::params![time::now_iso(), previous.session_id, previous.method],
                )?;
            }
            let client = auth::ClientMetadata {
                label: grant.label.clone().or(client.label),
                ..client
            };
            let issued = inner.auth.issue_session(
                connection,
                &grant.subject,
                &grant.scopes,
                SessionMethod::BrowserCookie,
                &client,
            )?;
            Ok(Ok((issued, grant.scopes)))
        })
        .await;
    match result {
        Ok(Ok((issued, scopes))) => {
            let (legacy, permissions) = auth::scope_response(&scopes);
            let mut response = json_response(
                StatusCode::OK,
                json!({
                    "authenticated": true,
                    "scopes": legacy,
                    "permissions": permissions,
                    "sessionMethod": SessionMethod::BrowserCookie.as_str(),
                    "expiresAt": time::format_iso(issued.expires_at_ms),
                }),
            );
            let cookie = session_cookie(
                &state.auth.cookie_name,
                &issued.token,
                issued.expires_at_ms,
                is_https(&headers),
            );
            if let Ok(value) = HeaderValue::from_str(&cookie) {
                response.headers_mut().append(header::SET_COOKIE, value);
            }
            no_store(response)
        }
        Ok(Err(ConsumeFailure::ScopeNotGranted)) => request_invalid("scope_not_granted"),
        // Only a client that proves its key can wait for an approval, and this one has none.
        Ok(Err(ConsumeFailure::Invalid | ConsumeFailure::ApprovalPending { .. })) => {
            auth_failure(CredentialFailure::Invalid)
        }
        Err(error) => internal_error("browser_session_issuance_failed", error),
    }
}

/// Answers only the desktop app that started this server, so that it can tell this one from
/// another listener at the same address.
async fn desktop_readiness(
    State(state): State<SharedState>,
    axum::extract::RawQuery(query): axum::extract::RawQuery,
) -> Response {
    let query = query.unwrap_or_default();
    let mut pairs = url::form_urlencoded::parse(query.as_bytes());
    let challenge = pairs.find(|(name, _)| name == "challenge");
    let proof = state.config.desktop.as_ref().zip(challenge);
    match proof.and_then(|(desktop, (_, challenge))| desktop.readiness_proof(&challenge)) {
        Some(proof) => ([(header::CONTENT_TYPE, "text/plain")], proof).into_response(),
        None => StatusCode::NOT_FOUND.into_response(),
    }
}

async fn oauth_token(
    State(state): State<SharedState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Response {
    let form: HashMap<String, String> = match serde_urlencoded_pairs(&body) {
        Some(form) => form,
        None => return schema_error(),
    };
    let field = |name: &str| form.get(name).map(String::as_str);
    // `AuthTokenExchangeRequest`: trimmed, non-blank strings, and a known device type. A row
    // Node can't decode would break its session listing, so nothing else is stored.
    let text = |name: &str| field(name).map(str::trim);
    let blank = ["subject_token", "scope", "client_label", "client_os"]
        .iter()
        .any(|name| text(name) == Some(""));
    if field("grant_type") != Some(t3_protocol::http::TOKEN_EXCHANGE_GRANT_TYPE)
        || field("requested_token_type") != Some(t3_protocol::http::ACCESS_TOKEN_TYPE)
        || text("subject_token").is_none()
        || blank
        || field("client_device_type").is_some_and(|kind| {
            !matches!(kind, "desktop" | "mobile" | "tablet" | "bot" | "unknown")
        })
    {
        return schema_error();
    }
    let renews = match field("subject_token_type") {
        Some(t3_protocol::http::BOOTSTRAP_TOKEN_TYPE) => false,
        Some(t3_protocol::http::ACCESS_TOKEN_TYPE) => true,
        _ => return schema_error(),
    };
    // `parseOAuthScope` then `filter(Schema.is(AuthGrantScope))`: unknown scopes are dropped.
    let requested_scopes = match text("scope") {
        None => None,
        Some(scope) => match parse_oauth_scope(scope) {
            Some(scopes) => {
                let known: Vec<String> = scopes
                    .into_iter()
                    .filter(|scope| auth::is_grant_scope(scope))
                    .collect();
                if known.is_empty() {
                    return request_invalid("invalid_scope");
                }
                Some(known)
            }
            None => return request_invalid("invalid_scope"),
        },
    };
    let proof = if headers.contains_key("dpop") {
        match crate::dpop::check_request(&headers, None, None, None) {
            Ok(proof) => Some(proof),
            Err(failure) => return dpop_challenge(auth_failure(failure)),
        }
    } else {
        None
    };
    let credential = text("subject_token").unwrap_or_default().to_owned();
    if renews {
        if requested_scopes.is_some() {
            return no_store(request_invalid("invalid_scope"));
        }
        let Some(proof) = proof else {
            return no_store(dpop_challenge(auth_failure(CredentialFailure::Invalid)));
        };
        let inner = state.clone();
        let renewed = state
            .write(move |connection| inner.auth.renew(connection, &credential, &proof))
            .await;
        return no_store(match renewed {
            Ok(Ok((issued, scopes))) => access_token(&issued, &scopes, true),
            Ok(Err(failure)) => auth_failure(failure),
            Err(error) => internal_error("access_token_issuance_failed", error),
        });
    }
    let client = client_metadata(
        &headers,
        Some(peer.ip()),
        text("client_label").map(str::to_owned),
        field("client_device_type").map(str::to_owned),
        text("client_os").map(str::to_owned),
    );
    let inner = state.clone();
    let bound = proof.is_some();
    let result = state
        .write(move |connection| {
            let key = proof.as_ref().map(|proof| proof.thumbprint.as_str());
            let grant = match inner.auth.consume_pairing_credential(
                connection,
                &credential,
                requested_scopes.as_deref(),
                key,
            ) {
                Ok(grant) => grant,
                Err(ConsumeFailure::ScopeNotGranted) => {
                    return Ok(Err(request_invalid("scope_not_granted")));
                }
                Err(ConsumeFailure::Invalid) => {
                    return Ok(Err(auth_failure(CredentialFailure::Invalid)));
                }
                Err(ConsumeFailure::ApprovalPending { pairing_link_id }) => {
                    let auth = &inner.auth;
                    auth.record_connect_request(connection, &pairing_link_id, &client)?;
                    return Ok(Err(json_response(
                        StatusCode::FORBIDDEN,
                        json!({
                            "_tag": "EnvironmentConnectApprovalPendingError",
                            "code": "connect_approval_pending",
                            "traceId": trace_id(),
                        }),
                    )));
                }
            };
            if let Some(key) = key.filter(|_| grant.subject == auth::CLOUD_CONNECT_SUBJECT) {
                inner.auth.trust_connect_device(connection, key, &client)?;
            }
            if let Some(proof) = &proof
                && let Err(failure) = inner.auth.spend_binding_proof(&grant.subject, proof)
            {
                return Ok(Err(auth_failure(failure)));
            }
            let client = auth::ClientMetadata {
                label: grant.label.clone().or(client.label),
                ..client
            };
            let method = match key {
                Some(_) => SessionMethod::Dpop,
                None => SessionMethod::Bearer,
            };
            if grant.desktop {
                connection.execute(
                    "UPDATE auth_sessions SET revoked_at = ?1
                     WHERE subject = ?2 AND method = ?3 AND revoked_at IS NULL AND expires_at > ?1",
                    rusqlite::params![time::now_iso(), grant.subject, method.as_str()],
                )?;
            }
            let issued = inner.auth.issue(
                connection,
                &auth::NewSession {
                    subject: &grant.subject,
                    scopes: &grant.scopes,
                    method,
                    client: &client,
                    runtime_mode_ceiling: None,
                    peer_link: false,
                    proof_key: key,
                    ttl_ms: None,
                },
            )?;
            Ok(Ok((issued, grant.scopes)))
        })
        .await;
    match result {
        Ok(Ok((issued, scopes))) => no_store(access_token(&issued, &scopes, bound)),
        Ok(Err(refused)) => no_store(refused),
        Err(error) => no_store(internal_error("access_token_issuance_failed", error)),
    }
}

/// `toAccessTokenResult`.
fn access_token(issued: &auth::IssuedSession, scopes: &[String], bound: bool) -> Response {
    json_response(
        StatusCode::OK,
        json!({
            "access_token": issued.token,
            "issued_token_type": t3_protocol::http::ACCESS_TOKEN_TYPE,
            "token_type": if bound { "DPoP" } else { "Bearer" },
            "expires_in": ((issued.expires_at_ms - time::now_ms()) / 1000).max(0),
            "scope": scopes.join(" "),
        }),
    )
}

/// `application/x-www-form-urlencoded` → map (`+` is a space).
fn serde_urlencoded_pairs(body: &[u8]) -> Option<HashMap<String, String>> {
    let text = std::str::from_utf8(body).ok()?;
    let decode = |part: &str| {
        let spaced = part.replace('+', " ");
        let bytes = spaced.as_bytes();
        let mut out = Vec::with_capacity(bytes.len());
        let mut index = 0;
        while index < bytes.len() {
            if bytes[index] == b'%'
                && let Some(value) = spaced
                    .get(index + 1..index + 3)
                    .and_then(|hex| u8::from_str_radix(hex, 16).ok())
            {
                out.push(value);
                index += 3;
                continue;
            }
            out.push(bytes[index]);
            index += 1;
        }
        String::from_utf8(out).ok()
    };
    let mut form = HashMap::new();
    for pair in text.split('&').filter(|pair| !pair.is_empty()) {
        let (name, value) = pair.split_once('=').unwrap_or((pair, ""));
        form.insert(decode(name)?, decode(value)?);
    }
    Some(form)
}

async fn issue_ticket(state: SharedState, headers: HeaderMap, audience: Option<&str>) -> Response {
    match authenticate(&state, &headers).await {
        Ok(session) => {
            let (ticket, expires_at) = state.auth.issue_websocket_ticket(&session, audience);
            no_store(json_response(
                StatusCode::OK,
                json!({"ticket": ticket, "expiresAt": time::format_iso(expires_at)}),
            ))
        }
        Err(failure) => denied(&headers, failure),
    }
}

async fn websocket_ticket(State(state): State<SharedState>, headers: HeaderMap) -> Response {
    issue_ticket(state, headers, None).await
}

async fn websocket_ticket_for_use(
    State(state): State<SharedState>,
    Path(audience): Path<String>,
    headers: HeaderMap,
) -> Response {
    match audience.as_str() {
        "rpc" => issue_ticket(state, headers, Some("rpc")).await,
        "media" => issue_ticket(state, headers, Some("media")).await,
        _ => match authenticate(&state, &headers).await {
            Ok(_) => schema_error(),
            Err(failure) => denied(&headers, failure),
        },
    }
}

async fn pairing_token(
    State(state): State<SharedState>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Response {
    let session = match authenticate(&state, &headers).await {
        Ok(session) => session,
        Err(failure) => return denied(&headers, failure),
    };
    if !session.has_scope("access:write") {
        return scope_required("access:write");
    }
    // The payload is required and `label` is a `TrimmedNonEmptyString` when present.
    let input: Value = match serde_json::from_slice::<Value>(&body) {
        Ok(input)
            if input.is_object()
                && input.get("label").is_none_or(|label| {
                    label.as_str().is_some_and(|label| !label.trim().is_empty())
                }) =>
        {
            input
        }
        _ => return schema_error(),
    };
    let peer_link = match input.get("purpose") {
        None => false,
        Some(purpose) if purpose == "peer-link" && input.get("access").is_some() => true,
        Some(_) => return schema_error(),
    };
    let bind_to_session_key = !peer_link
        && match input.get("bindToSessionKey") {
            None => false,
            Some(Value::Bool(true)) => true,
            Some(_) => return schema_error(),
        };
    let access = match input.get("access") {
        None => None,
        Some(Value::String(access)) => match crate::mcp_oauth::approval_prefix(access) {
            Some(prefix) => Some((access.clone(), prefix)),
            None => return schema_error(),
        },
        Some(_) => return schema_error(),
    };
    let label = input
        .get("label")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|label| !label.is_empty())
        .map(str::to_owned);
    let scopes: Vec<String> = match (&access, input.get("scopes")) {
        // An approval code carries its level's scopes, whatever else was asked for.
        (Some((level, _)), _) => crate::mcp_oauth::mcp_client_scopes(level)
            .into_iter()
            .map(str::to_owned)
            .collect(),
        (None, None) => auth::standard_scopes(),
        (None, Some(Value::Array(list))) => {
            let scopes: Option<Vec<String>> = list
                .iter()
                .map(|s| {
                    s.as_str()
                        .filter(|s| auth::is_grant_scope(s))
                        .map(str::to_owned)
                })
                .collect();
            let unique = |scopes: &[String]| {
                scopes
                    .iter()
                    .enumerate()
                    .all(|(i, scope)| !scopes[..i].contains(scope))
            };
            // An unknown scope fails the `AuthGrantScopes` schema; an empty or repeated list
            // decodes and is refused after.
            match scopes {
                None => return schema_error(),
                Some(scopes) if !scopes.is_empty() && unique(&scopes) => scopes,
                Some(_) => return request_invalid("invalid_scope"),
            }
        }
        (None, Some(_)) => return schema_error(),
    };
    // A session may only hand out scopes it holds.
    if let Some(missing) = scopes.iter().find(|scope| !session.has_scope(scope)) {
        return scope_required(missing);
    }
    let proof_key = session.proof_key.filter(|_| bind_to_session_key);
    if bind_to_session_key && proof_key.is_none() {
        return request_invalid("session_key_required");
    }
    if let Some(message) = crate::host::managed_policy::pairing_refusal() {
        return json_response(
            StatusCode::FORBIDDEN,
            json!({ "_tag": "EnvironmentHttpForbiddenError", "message": message }),
        );
    }
    let inner = state.clone();
    let label_for_row = label.clone();
    let result = state
        .write({
            let access = access.clone();
            move |connection| match access {
                Some((level, prefix)) => auth::create_mcp_approval_code(
                    connection,
                    &scopes,
                    &level,
                    (!peer_link).then_some(prefix),
                    label_for_row.as_deref(),
                    auth::PAIRING_TTL_MS,
                    proof_key.as_deref(),
                ),
                None => inner.auth.create_pairing_link(
                    connection,
                    &scopes,
                    auth::PAIRING_LINK_SUBJECT,
                    label_for_row.as_deref(),
                    auth::PAIRING_TTL_MS,
                    proof_key.as_deref(),
                ),
            }
        })
        .await;
    match result {
        Ok(link) => {
            let mut body = json!({"id": link.id, "credential": link.credential});
            if let Some(label) = label {
                body["label"] = json!(label);
            }
            body["expiresAt"] = json!(time::format_iso(link.expires_at_ms));
            if let Some((level, _)) = access {
                body["access"] = json!(level);
                if peer_link {
                    body["purpose"] = json!("peer-link");
                }
            }
            json_response(StatusCode::OK, body)
        }
        Err(error) => internal_error("pairing_credential_issuance_failed", error),
    }
}

/// `POST /api/auth/pairing-links/revoke` (`revokePairingLink`, `AuthPairingLinks.revoke`):
/// `{revoked}` is false for a link already spent, revoked or answered.
async fn revoke_pairing_link(
    State(state): State<SharedState>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Response {
    let session = match authenticate(&state, &headers).await {
        Ok(session) => session,
        Err(failure) => return denied(&headers, failure),
    };
    if !session.has_scope("access:write") {
        return scope_required("access:write");
    }
    let Some(id) = serde_json::from_slice::<Value>(&body)
        .ok()
        .and_then(|input| input.get("id")?.as_str().map(str::to_owned))
    else {
        return schema_error();
    };
    let inner = state.clone();
    let result = state
        .write(move |connection| {
            let revoked = access::revoke_pairing_link(connection, &id)?;
            if revoked {
                inner.auth.notify_access_changed();
            }
            Ok(revoked)
        })
        .await;
    match result {
        Ok(revoked) => json_response(StatusCode::OK, json!({ "revoked": revoked })),
        Err(error) => internal_error("pairing_link_revoke_failed", error),
    }
}

/// A `TrimmedNonEmptyString` field of an auth route's JSON body.
fn trimmed_field(body: &[u8], key: &str) -> Option<String> {
    serde_json::from_slice::<Value>(body)
        .ok()
        .and_then(|input| input.get(key)?.as_str().map(str::trim).map(str::to_owned))
        .filter(|value| !value.is_empty())
}

/// `POST /api/auth/connect-devices/approve` (`approveConnectDevice`,
/// `trustFromActiveConnectRequest`): trusts the device key of a live connect request waiting for
/// approval, which ends that request.
async fn approve_connect_device(
    State(state): State<SharedState>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Response {
    let session = match authenticate(&state, &headers).await {
        Ok(session) => session,
        Err(failure) => return denied(&headers, failure),
    };
    if !session.has_scope("access:write") {
        return scope_required("access:write");
    }
    let Some(id) = trimmed_field(&body, "pairingLinkId") else {
        return schema_error();
    };
    let inner = state.clone();
    let result = state
        .write(move |connection| {
            let approved = access::approve_connect_device(connection, &id)?;
            if approved {
                inner.auth.notify_access_changed();
            }
            Ok(approved)
        })
        .await;
    match result {
        Ok(approved) => json_response(StatusCode::OK, json!({ "approved": approved })),
        Err(error) => internal_error("connect_device_approve_failed", error),
    }
}

/// `POST /api/auth/connect-devices/revoke` (`revokeConnectDevice`): the device's trust, its
/// unspent connect credentials and its sessions go; `{revoked}` when any of them was there.
async fn revoke_connect_device(
    State(state): State<SharedState>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Response {
    let session = match authenticate(&state, &headers).await {
        Ok(session) => session,
        Err(failure) => return denied(&headers, failure),
    };
    if !session.has_scope("access:write") {
        return scope_required("access:write");
    }
    let Some(key) = trimmed_field(&body, "proofKeyThumbprint") else {
        return schema_error();
    };
    let inner = state.clone();
    let result = state
        .write(move |connection| {
            let (revoked, changed) = access::revoke_connect_device(connection, &key)?;
            if changed {
                inner.auth.notify_access_changed();
            }
            Ok(revoked)
        })
        .await;
    match result {
        Ok(revoked) => json_response(StatusCode::OK, json!({ "revoked": revoked })),
        Err(error) => internal_error("connect_device_revoke_failed", error),
    }
}

/// `POST /api/auth/clients/revoke` (`revokeClient`): `{revoked}`; the caller cannot revoke itself.
async fn revoke_client(
    State(state): State<SharedState>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Response {
    let session = match authenticate(&state, &headers).await {
        Ok(session) => session,
        Err(failure) => return denied(&headers, failure),
    };
    if !session.has_scope("access:write") {
        return scope_required("access:write");
    }
    let Some(target) = serde_json::from_slice::<Value>(&body)
        .ok()
        .and_then(|input| input.get("sessionId")?.as_str().map(str::to_owned))
    else {
        return schema_error();
    };
    if target == session.session_id {
        return json_response(
            StatusCode::FORBIDDEN,
            json!({
                "_tag": "EnvironmentOperationForbiddenError",
                "code": "operation_forbidden",
                "reason": "current_session_revoke_not_allowed",
                "traceId": trace_id(),
            }),
        );
    }
    let inner = state.clone();
    let current = session.session_id.clone();
    let result = state
        .write(move |connection| {
            let revoked = access::revoke_client_session(connection, Some(&current), &target)?;
            if revoked {
                inner.auth.notify_access_changed();
            }
            Ok(revoked)
        })
        .await;
    match result {
        Ok(revoked) => json_response(StatusCode::OK, json!({ "revoked": revoked })),
        Err(error) => internal_error("client_session_revoke_failed", error),
    }
}

/// `POST /api/auth/clients/revoke-others` (`revokeOtherClients`): every other session, trusted
/// T3 Connect device and unspent pairing link goes; `{revokedCount}` counts sessions.
async fn revoke_other_clients(State(state): State<SharedState>, headers: HeaderMap) -> Response {
    let session = match authenticate(&state, &headers).await {
        Ok(session) => session,
        Err(failure) => return denied(&headers, failure),
    };
    if !session.has_scope("access:write") {
        return scope_required("access:write");
    }
    let inner = state.clone();
    let current = session.session_id.clone();
    let result = state
        .write(move |connection| {
            let now = time::now_iso();
            let keep = access::proof_key_of(connection, &current)?;
            access::revoke_unspent_links(connection, None, keep.as_deref(), true, &now)?;
            connection.execute(
                "DELETE FROM auth_connect_devices WHERE proof_key_thumbprint IS NOT ?1",
                [&keep],
            )?;
            let revoked = connection.execute(
                "UPDATE auth_sessions SET revoked_at = ?1 WHERE session_id <> ?2 AND revoked_at IS NULL",
                rusqlite::params![now, current],
            )?;
            auth::OTHER_SESSION_REVOCATIONS.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            inner.auth.notify_access_changed();
            Ok(revoked)
        })
        .await;
    match result {
        Ok(count) => json_response(StatusCode::OK, json!({ "revokedCount": count })),
        Err(error) => internal_error("client_session_revoke_failed", error),
    }
}

/// What every orchestration read asks of its caller. Authentication runs before the protocol
/// header is decoded, as Effect's HttpApi security does.
pub(crate) async fn orchestration_reader(
    state: &SharedState,
    headers: &HeaderMap,
) -> Result<(), Response> {
    let session = match authenticate(state, headers).await {
        Ok(session) => session,
        Err(failure) => return Err(denied(headers, failure)),
    };
    if auth::header(headers, t3_protocol::http::ORCHESTRATION_PROTOCOL_HEADER) != Some("2") {
        return Err(schema_error());
    }
    if !session.has_scope("orchestration:read") {
        return Err(scope_required("orchestration:read"));
    }
    Ok(())
}

/// `Number(text)`, when it is a cursor.
fn safe_integer(text: &str) -> Option<i64> {
    let text = text.trim();
    let number: f64 = if text.is_empty() {
        0.0
    } else {
        text.parse().ok()?
    };
    (number.fract() == 0.0 && (0.0..=9_007_199_254_740_991.0).contains(&number))
        .then_some(number as i64)
}

async fn orchestration_shell(
    State(state): State<SharedState>,
    headers: HeaderMap,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    if let Err(refusal) = orchestration_reader(&state, &headers).await {
        return refusal;
    }
    let asked = |key: &str| query.get(key).is_some_and(|value| value == "1");
    let trims = shell_trim::Trims {
        idle_subagents: asked("omitIdleSubagents"),
        older_settled: asked("omitOlderSettled"),
    };
    let compact = Compact {
        shell: asked("compactShell"),
        ids: asked("compactIds"),
    };
    // A client that holds rows names their cursor; a small answer tells it to keep them.
    if let Some(after) = query.get("resumeFrom").and_then(|text| safe_integer(text)) {
        let engine = state.orchestrator.engine.clone();
        match state
            .read(move |connection| shell_stream::is_resumable(connection, &engine, after))
            .await
        {
            Ok(true) => return json_response(StatusCode::OK, json!({"resumable": true})),
            Ok(false) => {}
            Err(error) => return internal_error("shell_snapshot_failed", error),
        }
    }
    match state
        .read(move |connection| shell_trim::read_subscriber_snapshot(connection, trims))
        .await
    {
        Ok(mut snapshot) => {
            crate::forge::enrichment::enrich(&mut snapshot["projects"]);
            snapshot["projectIdentities"] =
                json!(crate::forge::enrichment::digest(&snapshot["projects"]));
            let snapshot = shell_wire::encode_container(
                snapshot,
                compact,
                &["projects", "threads", "archivedThreads"],
            );
            json_response(StatusCode::OK, snapshot)
        }
        Err(error) => internal_error("shell_snapshot_failed", error),
    }
}

/// `EnvironmentPullRequestsHttpApi.diff`: a page of a pull request's patch
/// (`PullRequestService.diff`), for the diff viewers.
async fn pull_request_diff(
    State(state): State<SharedState>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Response {
    if let Err(failure) = authenticate(&state, &headers).await {
        return denied(&headers, failure);
    }
    let Ok(payload) = serde_json::from_slice::<Value>(&body) else {
        return schema_error();
    };
    let Ok(reference) = crate::forge::pr_reads::Ref::from_payload(&payload) else {
        return schema_error();
    };
    let cursor = payload["cursor"].as_str().filter(|c| !c.trim().is_empty());
    match crate::forge::pr_checks::diff(&state, &reference, cursor).await {
        Ok(result) => json_response(StatusCode::OK, result),
        Err(error) => json_response(StatusCode::SERVICE_UNAVAILABLE, error),
    }
}

const ALLOWED_HEADERS: &str = "authorization,b3,traceparent,content-type,content-encoding,dpop,if-none-match,if-modified-since,x-t3-orchestration-protocol";

/// `http.ts:491-531`: non-credentialed wildcard CORS, plus credentialed CORS for the dev origin
/// and the desktop renderer origins when a dev URL is set.
async fn cors(State(state): State<SharedState>, request: Request, next: Next) -> Response {
    // MCP refuses every browser origin itself, so nothing here may answer for it.
    let path = request.uri().path();
    if path == "/mcp" || path.starts_with(crate::host::mcp_relay::PATH_PREFIX) {
        return next.run(request).await;
    }
    let origin = auth::header(request.headers(), "origin").map(str::to_owned);
    let credentialed = state.config.is_dev()
        && origin
            .as_deref()
            .is_some_and(|origin| state.auth.trusted_origins().iter().any(|t| t == origin));
    let preflight = request.method() == Method::OPTIONS;
    let mut response = if preflight {
        Response::builder()
            .status(StatusCode::NO_CONTENT)
            .body(Body::empty())
            .expect("static response")
    } else {
        next.run(request).await
    };
    let headers = response.headers_mut();
    if credentialed {
        if let Some(origin) = origin
            .as_deref()
            .and_then(|o| HeaderValue::from_str(o).ok())
        {
            headers.insert(header::ACCESS_CONTROL_ALLOW_ORIGIN, origin);
        }
        headers.insert(
            header::ACCESS_CONTROL_ALLOW_CREDENTIALS,
            HeaderValue::from_static("true"),
        );
        headers.append(header::VARY, HeaderValue::from_static("Origin"));
    } else {
        headers.insert(
            header::ACCESS_CONTROL_ALLOW_ORIGIN,
            HeaderValue::from_static("*"),
        );
        if state.config.is_dev() {
            headers.append(header::VARY, HeaderValue::from_static("Origin"));
        }
    }
    headers.insert(
        header::ACCESS_CONTROL_EXPOSE_HEADERS,
        HeaderValue::from_static("etag"),
    );
    if preflight {
        headers.insert(
            header::ACCESS_CONTROL_ALLOW_METHODS,
            HeaderValue::from_static("GET, POST, OPTIONS"),
        );
        headers.insert(
            header::ACCESS_CONTROL_MAX_AGE,
            HeaderValue::from_static("600"),
        );
        headers.insert(
            header::ACCESS_CONTROL_ALLOW_HEADERS,
            HeaderValue::from_static(ALLOWED_HEADERS),
        );
    }
    response
}

/// `parseOAuthScope`: space-separated RFC 6749 scope tokens, deduplicated; `None` if malformed.
fn parse_oauth_scope(value: &str) -> Option<Vec<String>> {
    let valid = |token: &str| {
        !token.is_empty()
            && token
                .chars()
                .all(|c| matches!(c, '\u{21}' | '\u{23}'..='\u{5b}' | '\u{5d}'..='\u{7e}'))
    };
    let mut scopes: Vec<String> = Vec::new();
    for token in value.split(' ') {
        if !valid(token) {
            return None;
        }
        if !scopes.iter().any(|seen| seen == token) {
            scopes.push(token.to_owned());
        }
    }
    Some(scopes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn oauth_scopes_parse_like_node() {
        assert_eq!(
            parse_oauth_scope("a b a").unwrap(),
            vec!["a".to_owned(), "b".to_owned()]
        );
        assert!(parse_oauth_scope("a  b").is_none());
        assert!(parse_oauth_scope("a\"b").is_none());
    }

    #[test]
    fn http_date_matches_to_utc_string() {
        assert_eq!(
            http_date(time::parse_iso("2026-12-12T13:00:12.654Z").unwrap()),
            "Sat, 12 Dec 2026 13:00:12 GMT"
        );
    }

    #[test]
    fn decodes_form_bodies() {
        let form = serde_urlencoded_pairs(b"a=b%20c&scope=x+y&empty=").unwrap();
        assert_eq!(form["a"], "b c");
        assert_eq!(form["scope"], "x y");
        assert_eq!(form["empty"], "");
    }
}
