//! T3 Code as an OAuth authorization server for outside MCP clients (`auth/McpOAuth.ts`,
//! `auth/mcpOAuthHttp.ts`): RFC 9728 and RFC 8414 metadata, stateless registration with signed
//! client ids, authorization through the approval page, the code exchange, and revocation.
//! Origins come from the request, so loopback, Tailscale and tunnels all work.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Mutex;
use std::sync::atomic::Ordering;

use axum::Router;
use axum::body::Body;
use axum::extract::{ConnectInfo, State};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, Uri, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{any, get};
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use hmac::{Hmac, Mac};
use rusqlite::{OptionalExtension, params};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

use crate::SharedState;
use crate::auth::{self, MCP_CLIENT_SUBJECT, NewSession, SessionMethod};
use crate::secrets::SecretStore;

const SIGNING_SECRET_NAME: &str = "mcp-oauth-signing-key";
const AUTHORIZATION_CODE_TTL_MS: i64 = 60_000;
const MAX_CLIENT_NAME_LENGTH: usize = 100;
const MAX_REDIRECT_URIS: usize = 10;
const MAX_REDIRECT_URI_LENGTH: usize = 512;
/// Past the original five-URI limit, the client id must still fit in an authorize URL.
const MAX_UNBOUNDED_CLIENT_ID_REDIRECT_URIS: usize = 5;
const MAX_CLIENT_ID_LENGTH: usize = 10_240;
/// Larger than any request an OAuth client sends.
const MAX_REQUEST_BYTES: usize = 8 * 1024 * 1024;
const DEFAULT_CLIENT_NAME: &str = "MCP client";
const MCP_PEER_LINK_SOFTWARE_ID: &str = "t3code-peer-link";
const MCP_APPROVAL_SUBJECT_PREFIX: &str = "mcp-approval:";
const APPROVAL_PAGE_PATH: &str = "/connect-agent";
const SCOPES: [&str; 2] = ["orchestration:read", "orchestration:operate"];
const ACCESS_LEVELS: [&str; 5] = [
    "read-only",
    "approval-required",
    "auto-accept-edits",
    "auto",
    "full-access",
];

type HmacSha256 = Hmac<Sha256>;

struct PendingCode {
    client_id: String,
    client_name: String,
    peer_link: bool,
    redirect_uri: String,
    code_challenge: String,
    resource: String,
    access: String,
    approved_at_revocation_count: u64,
    expires_at_ms: i64,
}

/// The signing key and the codes waiting to be exchanged; both live as long as the server.
pub struct McpOAuth {
    key: Vec<u8>,
    codes: Mutex<HashMap<String, PendingCode>>,
}

impl McpOAuth {
    /// For a command on a home nobody serves: it signs nothing, so it leaves no key behind.
    pub fn unsaved() -> std::io::Result<Self> {
        let mut key = vec![0; 32];
        getrandom::fill(&mut key).map_err(std::io::Error::other)?;
        Ok(Self {
            key,
            codes: Mutex::default(),
        })
    }

    /// Like Node, the signing key is created at startup.
    pub fn load(secrets: &SecretStore) -> std::io::Result<Self> {
        Ok(Self {
            key: secrets.get_or_create_random(SIGNING_SECRET_NAME, 32)?,
            codes: Mutex::default(),
        })
    }

    fn sign(&self, domain: &str, payload: &str) -> String {
        let mut mac = HmacSha256::new_from_slice(&self.key).expect("HMAC takes any key length");
        mac.update(format!("{domain}.{payload}").as_bytes());
        URL_SAFE_NO_PAD.encode(mac.finalize().into_bytes())
    }

    /// `PayloadSigner.verify`: only the canonical encoding of a matching tag passes.
    fn verify(&self, domain: &str, payload: &str, signature: &str) -> bool {
        let Ok(tag) = URL_SAFE_NO_PAD.decode(signature) else {
            return false;
        };
        if URL_SAFE_NO_PAD.encode(&tag) != signature {
            return false;
        }
        let mut mac = HmacSha256::new_from_slice(&self.key).expect("HMAC takes any key length");
        mac.update(format!("{domain}.{payload}").as_bytes());
        mac.verify_slice(&tag).is_ok()
    }

    fn sign_client_id(&self, name: &str, redirect_uris: &[String], peer_link: bool) -> String {
        let mut payload = json!({"v": 1, "n": name, "r": redirect_uris});
        if peer_link {
            payload["p"] = json!(1);
        }
        let body = URL_SAFE_NO_PAD.encode(payload.to_string());
        let signature = self.sign("mcp-client-id", &body);
        format!("{body}.{signature}")
    }

    fn parse_client_id(&self, client_id: &str) -> Option<Client> {
        let mut parts = client_id.split('.');
        let (body, signature) = (parts.next()?, parts.next()?);
        if body.is_empty() || signature.is_empty() || parts.next().is_some() {
            return None;
        }
        if !self.verify("mcp-client-id", body, signature) {
            return None;
        }
        let json: Value = serde_json::from_slice(&URL_SAFE_NO_PAD.decode(body).ok()?).ok()?;
        if json.get("v") != Some(&json!(1)) {
            return None;
        }
        let peer_link = match json.get("p") {
            None => false,
            Some(p) if p == &json!(1) => true,
            Some(_) => return None,
        };
        Some(Client {
            client_id: client_id.to_owned(),
            name: json.get("n")?.as_str()?.to_owned(),
            redirect_uris: json
                .get("r")?
                .as_array()?
                .iter()
                .map(|uri| uri.as_str().map(str::to_owned))
                .collect::<Option<_>>()?,
            peer_link,
        })
    }

    fn csrf_token(&self, holder: &str, authorization: &Authorization) -> String {
        self.sign(
            "mcp-csrf",
            &json!([
                holder,
                authorization.client.client_id,
                authorization.redirect_uri,
                authorization.code_challenge
            ])
            .to_string(),
        )
    }
}

struct Client {
    client_id: String,
    name: String,
    redirect_uris: Vec<String>,
    peer_link: bool,
}

struct Urls {
    issuer: String,
    resource: String,
}

/// The origin the request reached, honouring `X-Forwarded-Proto: https`.
pub fn request_origin(headers: &HeaderMap) -> String {
    let https = auth::header(headers, "x-forwarded-proto") == Some("https");
    auth::header(headers, "host")
        .and_then(|host| {
            url::Url::parse(&format!(
                "{}://{host}/",
                if https { "https" } else { "http" }
            ))
            .ok()
        })
        .map_or_else(
            || "http://localhost".to_owned(),
            |url| url.origin().ascii_serialization(),
        )
}

fn request_urls(headers: &HeaderMap) -> Urls {
    let origin = request_origin(headers);
    Urls {
        resource: format!("{origin}/mcp"),
        issuer: origin,
    }
}

pub fn routes() -> Router<SharedState> {
    Router::new()
        .route(
            "/.well-known/oauth-protected-resource",
            get(protected_resource),
        )
        .route(
            "/.well-known/oauth-protected-resource/mcp",
            get(protected_resource),
        )
        .route(
            "/.well-known/oauth-authorization-server",
            get(authorization_server),
        )
        .route("/oauth/mcp/authorize", any(dispatch))
        .route("/oauth/mcp/register", any(dispatch))
        .route("/oauth/mcp/approval", any(dispatch))
        .route("/oauth/mcp/decision", any(dispatch))
        .route("/oauth/mcp/token", any(dispatch))
        .route("/oauth/mcp/revoke", any(dispatch))
}

/// Each endpoint takes one method; any other falls through to the static app as Node's router
/// does (a method router would add an `Allow` header Node doesn't send).
async fn dispatch(State(state): State<SharedState>, request: axum::extract::Request) -> Response {
    let path = request.uri().path().to_owned();
    let wanted = if path == "/oauth/mcp/authorize" {
        matches!(*request.method(), Method::GET | Method::HEAD)
    } else {
        request.method() == Method::POST
    };
    if !wanted {
        return crate::static_app::handle(State(state), request).await;
    }
    let peer = request
        .extensions()
        .get::<ConnectInfo<SocketAddr>>()
        .map(|info| info.0);
    let (parts, body) = request.into_parts();
    if path == "/oauth/mcp/authorize" {
        return authorize(&state, &parts.headers, &parts.uri).await;
    }
    let Ok(body) = axum::body::to_bytes(body, MAX_REQUEST_BYTES).await else {
        return schema_error();
    };
    let headers = parts.headers;
    match path.as_str() {
        "/oauth/mcp/register" => register(&state, &body),
        "/oauth/mcp/approval" => approval(&state, &headers, &body).await,
        "/oauth/mcp/decision" => decision(&state, &headers, &body).await,
        "/oauth/mcp/token" => token(&state, peer, &headers, &body).await,
        _ => revoke(&state, &headers, &body).await,
    }
}

fn json_response(status: StatusCode, body: &Value) -> Response {
    (
        status,
        [(header::CONTENT_TYPE, "application/json")],
        body.to_string(),
    )
        .into_response()
}

/// OAuth responses carry credentials and must not be cached (`noStore`).
fn no_store(mut response: Response) -> Response {
    let headers = response.headers_mut();
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    headers.insert(header::PRAGMA, HeaderValue::from_static("no-cache"));
    response
}

/// An empty body of no declared size, sent chunked as Node sends it.
fn empty(status: StatusCode) -> Response {
    (
        status,
        Body::from_stream(futures_util::stream::empty::<std::io::Result<Vec<u8>>>()),
    )
        .into_response()
}

/// `HttpApiSchemaError`: a payload that fails its schema gets an empty 400.
pub(crate) fn schema_error() -> Response {
    empty(StatusCode::BAD_REQUEST)
}

enum Payload {
    Json,
    Form,
}

/// The HTTP API's content-type dispatch: a missing type reads as JSON, anything the endpoint
/// doesn't take is a 415.
fn content_type_refused(headers: &HeaderMap, expected: Payload) -> Option<Response> {
    let media = auth::header(headers, "content-type")
        .map(|value| {
            value
                .split(';')
                .next()
                .unwrap_or_default()
                .trim()
                .to_ascii_lowercase()
        })
        .unwrap_or_else(|| "application/json".to_owned());
    let wanted = match expected {
        Payload::Json => "application/json",
        Payload::Form => "application/x-www-form-urlencoded",
    };
    (media != wanted).then(|| {
        (
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            [(header::CONTENT_TYPE, "text/plain")],
            format!("Unsupported content-type: {media}"),
        )
            .into_response()
    })
}

async fn protected_resource(headers: HeaderMap) -> Response {
    let urls = request_urls(&headers);
    json_response(
        StatusCode::OK,
        &json!({
            "resource": urls.resource,
            "authorization_servers": [urls.issuer],
            "scopes_supported": SCOPES,
            "bearer_methods_supported": ["header"],
            "resource_name": "T3 Code",
        }),
    )
}

async fn authorization_server(headers: HeaderMap) -> Response {
    let issuer = request_urls(&headers).issuer;
    json_response(
        StatusCode::OK,
        &json!({
            "issuer": issuer,
            "authorization_endpoint": format!("{issuer}/oauth/mcp/authorize"),
            "token_endpoint": format!("{issuer}/oauth/mcp/token"),
            "registration_endpoint": format!("{issuer}/oauth/mcp/register"),
            "revocation_endpoint": format!("{issuer}/oauth/mcp/revoke"),
            "response_types_supported": ["code"],
            "grant_types_supported": ["authorization_code"],
            "code_challenge_methods_supported": ["S256"],
            "token_endpoint_auth_methods_supported": ["none"],
            "scopes_supported": SCOPES,
            "authorization_response_iss_parameter_supported": true,
        }),
    )
}

/// JavaScript's `String.prototype.trim` whitespace, which includes the BOM.
pub(crate) fn js_trim(text: &str) -> &str {
    text.trim_matches(|c: char| c.is_whitespace() || c == '\u{feff}')
}

fn utf16_len(text: &str) -> usize {
    text.encode_utf16().count()
}

/// `slice(0, n)` in UTF-16 units; a pair it would split is left out whole.
pub(crate) fn utf16_prefix(text: &str, units: usize) -> &str {
    let mut used = 0;
    for (index, c) in text.char_indices() {
        used += c.len_utf16();
        if used > units {
            return &text[..index];
        }
    }
    text
}

fn registration_error(error: &str, description: &str) -> Response {
    json_response(
        StatusCode::BAD_REQUEST,
        &json!({"error": error, "error_description": description}),
    )
}

/// `AuthMcpClientRegistration` as Effect's schema decodes it, first issue only.
fn decode_registration(body: &[u8]) -> Result<Map<String, Value>, String> {
    let Ok(value) = serde_json::from_slice::<Value>(body) else {
        return Err("Expected a valid JSON string".into());
    };
    let Value::Object(object) = value else {
        return Err("Expected object".into());
    };
    for key in ["client_name", "software_id"] {
        if object.get(key).is_some_and(|v| !v.is_string()) {
            return Err(format!("Expected string\n  at [\"{key}\"]"));
        }
    }
    match object.get("redirect_uris") {
        None => {}
        Some(Value::Array(list)) => {
            if let Some(at) = list.iter().position(|uri| !uri.is_string()) {
                return Err(format!("Expected string\n  at [\"redirect_uris\"][{at}]"));
            }
        }
        Some(_) => return Err("Expected array\n  at [\"redirect_uris\"]".into()),
    }
    if object
        .get("token_endpoint_auth_method")
        .is_some_and(|v| !v.is_string())
    {
        return Err("Expected string\n  at [\"token_endpoint_auth_method\"]".into());
    }
    Ok(object)
}

/// `parseRedirect`: https, or http on a loopback name, with no userinfo or fragment.
fn parse_redirect(value: &str) -> Option<url::Url> {
    if utf16_len(value) > MAX_REDIRECT_URI_LENGTH || value.contains('#') {
        return None;
    }
    let url = url::Url::parse(value).ok()?;
    let allowed = url.scheme() == "https"
        || (url.scheme() == "http"
            && url
                .host_str()
                .is_some_and(|host| matches!(host, "localhost" | "127.0.0.1" | "[::1]")));
    (allowed && url.username().is_empty() && url.password().is_none()).then_some(url)
}

/// WHATWG `URL.search`.
fn search(url: &url::Url) -> String {
    match url.query() {
        Some(query) if !query.is_empty() => format!("?{query}"),
        _ => String::new(),
    }
}

/// WHATWG `URL.host`: the hostname, with the port unless it is the scheme's default.
fn host(url: &url::Url) -> String {
    let name = url.host_str().unwrap_or_default();
    match url.port() {
        Some(port) => format!("{name}:{port}"),
        None => name.to_owned(),
    }
}

/// `redirectMatches`: loopback redirects ignore the port (RFC 8252 §7.3); https ones match exactly.
fn redirect_matches(registered: &str, presented: &str) -> bool {
    let (Some(left), Some(right)) = (parse_redirect(registered), parse_redirect(presented)) else {
        return false;
    };
    if left.scheme() == "https" || right.scheme() == "https" {
        return left.as_str() == right.as_str();
    }
    left.host_str() == right.host_str()
        && left.path() == right.path()
        && search(&left) == search(&right)
}

fn same_resource(urls: &Urls, presented: Option<&str>) -> bool {
    let Some(presented) = presented else {
        return true;
    };
    if presented.contains('#') || presented.contains('?') {
        return false;
    }
    let Ok(url) = url::Url::parse(presented) else {
        return false;
    };
    if !search(&url).is_empty() || !url.username().is_empty() || url.password().is_some() {
        return false;
    }
    format!(
        "{}{}",
        url.origin().ascii_serialization(),
        url.path().trim_end_matches('/')
    ) == urls.resource
}

/// `redirectWith`: each parameter set as `URLSearchParams.set` does, re-serializing the query.
pub(crate) fn redirect_with(redirect_uri: &str, params: &[(&str, Option<&str>)]) -> String {
    let Ok(mut url) = url::Url::parse(redirect_uri) else {
        return redirect_uri.to_owned();
    };
    let mut pairs: Vec<(String, String)> = url.query_pairs().into_owned().collect();
    for (name, value) in params {
        let Some(value) = value else { continue };
        match pairs.iter().position(|(key, _)| key == name) {
            Some(first) => {
                pairs[first].1 = (*value).to_owned();
                let mut index = 0;
                pairs.retain(|(key, _)| {
                    let keep = key != name || index == first;
                    index += 1;
                    keep
                });
            }
            None => pairs.push(((*name).to_owned(), (*value).to_owned())),
        }
    }
    let query = url::form_urlencoded::Serializer::new(String::new())
        .extend_pairs(pairs)
        .finish();
    url.set_query(if query.is_empty() { None } else { Some(&query) });
    url.to_string()
}

/// `revoked_at, consumed_at, expires_at, proof_key_thumbprint, scopes` of a pairing link.
type PairingLinkRow = (
    Option<String>,
    Option<String>,
    String,
    Option<String>,
    String,
);

struct Authorization {
    client: Client,
    redirect_uri: String,
    code_challenge: String,
    state: Option<String>,
    resource: String,
    issuer: String,
}

enum AuthorizationError {
    /// Never redirected: the client or redirect isn't verified.
    Page(&'static str),
    Redirect {
        error: &'static str,
        description: String,
        redirect_uri: String,
        state: Option<String>,
    },
}

impl AuthorizationError {
    fn redirect(&self, issuer: &str) -> Option<String> {
        match self {
            Self::Page(_) => None,
            Self::Redirect {
                error,
                description,
                redirect_uri,
                state,
            } => Some(redirect_with(
                redirect_uri,
                &[
                    ("error", Some(error)),
                    ("error_description", Some(description)),
                    ("state", state.as_deref()),
                    ("iss", Some(issuer)),
                ],
            )),
        }
    }
}

fn is_code_challenge(text: &str) -> bool {
    text.len() == 43
        && text
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

/// `AuthMcpAuthorizationRequest`: every field an optional string.
fn decode_authorization_request(value: &Value) -> Option<HashMap<String, String>> {
    let object = value.as_object()?;
    let mut request = HashMap::new();
    for key in [
        "response_type",
        "client_id",
        "redirect_uri",
        "code_challenge",
        "code_challenge_method",
        "state",
        "resource",
    ] {
        match object.get(key) {
            None => {}
            Some(Value::String(text)) => {
                request.insert(key.to_owned(), text.clone());
            }
            Some(_) => return None,
        }
    }
    Some(request)
}

fn validate(
    oauth: &McpOAuth,
    urls: &Urls,
    request: &HashMap<String, String>,
) -> Result<Authorization, AuthorizationError> {
    let field = |key: &str| request.get(key).map(String::as_str);
    let client = oauth
        .parse_client_id(field("client_id").unwrap_or_default())
        .ok_or(AuthorizationError::Page(
            "This sign-in link names an unknown app. Start the sign-in again from it.",
        ))?;
    if client.peer_link
        && let Some(denial) = crate::host::managed_policy::links_disabled()
    {
        return Err(AuthorizationError::Page(denial));
    }
    let Some(redirect_uri) = field("redirect_uri").filter(|presented| {
        client
            .redirect_uris
            .iter()
            .any(|registered| redirect_matches(registered, presented))
    }) else {
        return Err(AuthorizationError::Page(
            "This sign-in link sends you to an address the app did not register.",
        ));
    };
    let state = field("state").map(str::to_owned);
    let fail = |error: &'static str, description: String| AuthorizationError::Redirect {
        error,
        description,
        redirect_uri: redirect_uri.to_owned(),
        state: state.clone(),
    };
    if field("response_type") != Some("code") {
        return Err(fail(
            "unsupported_response_type",
            "Only response_type=code is supported.".into(),
        ));
    }
    let Some(code_challenge) = field("code_challenge").filter(|challenge| {
        field("code_challenge_method") == Some("S256") && is_code_challenge(challenge)
    }) else {
        return Err(fail(
            "invalid_request",
            "PKCE with code_challenge_method=S256 is required.".into(),
        ));
    };
    if !same_resource(urls, field("resource")) {
        return Err(fail(
            "invalid_target",
            format!("This server only issues tokens for {}.", urls.resource),
        ));
    }
    Ok(Authorization {
        client,
        redirect_uri: redirect_uri.to_owned(),
        code_challenge: code_challenge.to_owned(),
        state,
        resource: urls.resource.clone(),
        issuer: urls.issuer.clone(),
    })
}

fn register(state: &SharedState, body: &[u8]) -> Response {
    let metadata = match decode_registration(body) {
        Ok(metadata) => metadata,
        Err(issue) => {
            return registration_error(
                "invalid_client_metadata",
                &format!("Invalid client metadata: {issue}"),
            );
        }
    };
    let raw_name = js_trim(
        metadata
            .get("client_name")
            .and_then(Value::as_str)
            .unwrap_or_default(),
    );
    let name = utf16_prefix(
        if raw_name.is_empty() {
            DEFAULT_CLIENT_NAME
        } else {
            raw_name
        },
        MAX_CLIENT_NAME_LENGTH,
    );
    let redirect_uris: Vec<String> = metadata
        .get("redirect_uris")
        .and_then(Value::as_array)
        .map(|list| {
            list.iter()
                .filter_map(|uri| uri.as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default();
    if redirect_uris.is_empty() || redirect_uris.len() > MAX_REDIRECT_URIS {
        return registration_error(
            "invalid_redirect_uri",
            &format!("Register between 1 and {MAX_REDIRECT_URIS} redirect URIs."),
        );
    }
    if !redirect_uris
        .iter()
        .all(|uri| parse_redirect(uri).is_some())
    {
        return registration_error(
            "invalid_redirect_uri",
            "Redirect URIs must be https, or http on localhost, 127.0.0.1 or [::1].",
        );
    }
    let peer_link =
        metadata.get("software_id").and_then(Value::as_str) == Some(MCP_PEER_LINK_SOFTWARE_ID);
    if peer_link && let Some(denial) = crate::host::managed_policy::links_disabled() {
        return registration_error("invalid_client_metadata", denial);
    }
    let client_id = state
        .mcp_oauth
        .sign_client_id(name, &redirect_uris, peer_link);
    if redirect_uris.len() > MAX_UNBOUNDED_CLIENT_ID_REDIRECT_URIS
        && client_id.len() > MAX_CLIENT_ID_LENGTH
    {
        return registration_error(
            "invalid_redirect_uri",
            "Redirect URIs are too long to fit in an authorization request.",
        );
    }
    no_store(json_response(
        StatusCode::CREATED,
        &json!({
            "client_id": client_id,
            "client_name": name,
            "redirect_uris": redirect_uris,
            "grant_types": ["authorization_code"],
            "response_types": ["code"],
            "token_endpoint_auth_method": "none",
        }),
    ))
}

const PAGE_HEADERS: [(header::HeaderName, &str); 5] = [
    (
        header::CONTENT_SECURITY_POLICY,
        "default-src 'none'; style-src 'unsafe-inline'; frame-ancestors 'none'",
    ),
    (header::X_FRAME_OPTIONS, "DENY"),
    (header::CACHE_CONTROL, "no-store"),
    (header::REFERRER_POLICY, "no-referrer"),
    (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
];

fn escape_html(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            c => out.push(c),
        }
    }
    out
}

const PAGE_STYLES: &str = r#"
  :root { color-scheme: light dark; font-family: ui-sans-serif, -apple-system, BlinkMacSystemFont, "Segoe UI", sans-serif; }
  body { margin: 0; min-height: 100vh; display: grid; place-items: center; padding: 32px 16px; background: #f6f7f9; color: #17191f; }
  main { width: min(100%, 440px); }
  h1 { margin: 0 0 8px; font-size: 20px; }
  p { margin: 0 0 12px; line-height: 1.5; color: #4b5060; }
  @media (prefers-color-scheme: dark) {
    body { background: #0f1115; color: #e6e8ee; }
    p { color: #a0a6b4; }
  }
"#;

/// `renderErrorPage` (`auth/mcpOAuthHtml.ts`).
fn error_page(description: &str) -> String {
    format!(
        "<!doctype html>\n<html lang=\"en\">\n  <head>\n    <meta charset=\"utf-8\" />\n    <meta name=\"viewport\" content=\"width=device-width, initial-scale=1\" />\n    <meta name=\"color-scheme\" content=\"light dark\" />\n    <title>{}</title>\n    <style>{PAGE_STYLES}</style>\n  </head>\n  <body>\n    <main><h1>This sign-in cannot continue</h1>\n    <p>{}</p>\n    <p>Close this page and start the sign-in again from your agent.</p></main>\n  </body>\n</html>",
        escape_html("Sign-in failed"),
        escape_html(description),
    )
}

fn redirect(location: &str) -> Response {
    let mut response = empty(StatusCode::FOUND);
    let headers = response.headers_mut();
    if let Ok(value) = HeaderValue::from_str(location) {
        headers.insert(header::LOCATION, value);
    }
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    headers.insert(
        header::REFERRER_POLICY,
        HeaderValue::from_static("no-referrer"),
    );
    response
}

/// `hostedApprovalUrl`: where the owner can approve by signing in, when the request came through
/// this environment's T3 Connect address.
async fn hosted_approval_url(
    state: &SharedState,
    issuer: &str,
    request: &url::Url,
) -> Option<String> {
    let link = state.connect.link_state().await.ok()?;
    let issuer = url::Url::parse(issuer).ok()?;
    if link["linked"] != true
        || link["linkRevoked"] == true
        || link["tunnelHostname"].as_str() != issuer.host_str()
    {
        return None;
    }
    let app = crate::cloud::public_config::agent_approval_app_url()
        .unwrap_or_else(|_| "https://app.t3.codes".into());
    let mut url = url::Url::parse(&app).ok()?.join("/approve-agent").ok()?;
    let mut added = false;
    {
        let mut query = url.query_pairs_mut();
        for (name, value) in request.query_pairs() {
            if name != "environment" {
                query.append_pair(&name, &value);
            } else if !std::mem::replace(&mut added, true) {
                query.append_pair("environment", &state.environment_id);
            }
        }
        if !added {
            query.append_pair("environment", &state.environment_id);
        }
    }
    Some(url.into())
}

async fn authorize(state: &SharedState, headers: &HeaderMap, uri: &Uri) -> Response {
    let urls = request_urls(headers);
    let path_and_query = uri.path_and_query().map_or("/", |p| p.as_str());
    let url = url::Url::parse(&format!("{}{path_and_query}", urls.issuer))
        .or_else(|_| url::Url::parse(&format!("http://localhost{path_and_query}")));
    let Ok(url) = url else {
        return schema_error();
    };
    // `Object.fromEntries(url.searchParams)`: the last of a repeated name wins.
    let request: HashMap<String, String> = url.query_pairs().into_owned().collect();
    match validate(&state.mcp_oauth, &urls, &request) {
        Ok(authorization) => {
            // A link needs a plain pairing code, so it stays on this environment's own page.
            let hosted = if authorization.client.peer_link {
                None
            } else {
                hosted_approval_url(state, &urls.issuer, &url).await
            };
            redirect(&hosted.unwrap_or_else(|| format!("{APPROVAL_PAGE_PATH}{}", search(&url))))
        }
        Err(AuthorizationError::Page(description)) => {
            let mut response = (
                StatusCode::BAD_REQUEST,
                [(header::CONTENT_TYPE, "text/html; charset=utf-8")],
                error_page(description),
            )
                .into_response();
            for (name, value) in PAGE_HEADERS {
                response
                    .headers_mut()
                    .insert(name, HeaderValue::from_static(value));
            }
            response
        }
        Err(error) => redirect(&error.redirect(&urls.issuer).unwrap_or_default()),
    }
}

fn approval_error(message: &str) -> Response {
    json_response(
        StatusCode::BAD_REQUEST,
        &json!({"_tag": "AuthMcpApprovalError", "message": message}),
    )
}

/// `forwardedAuthorization`: an unverified client is reported, anything else goes back to the
/// client through its verified redirect.
fn forwarded(
    state: &SharedState,
    urls: &Urls,
    request: &HashMap<String, String>,
) -> Result<Authorization, Response> {
    validate(&state.mcp_oauth, urls, request).map_err(|error| match error {
        AuthorizationError::Page(description) => approval_error(description),
        error => json_response(
            StatusCode::OK,
            &json!({"redirectTo": error.redirect(&urls.issuer).unwrap_or_default()}),
        ),
    })
}

pub(crate) fn mcp_client_scopes(access: &str) -> Vec<&'static str> {
    match access {
        "read-only" => vec!["orchestration:read"],
        "full-access" => vec![
            "orchestration:read",
            "orchestration:operate",
            "settings:write",
            "source-control:write",
        ],
        _ => vec!["orchestration:read", "orchestration:operate"],
    }
}

/// `approvingSession`: a session that manages access and holds the scopes it would hand out.
async fn approving_session(
    state: &SharedState,
    headers: &HeaderMap,
    authorization: &Authorization,
) -> Option<(String, Vec<String>)> {
    let headers = headers.clone();
    let inner = state.clone();
    let session = state
        .read(move |connection| Ok(inner.auth.authenticate(connection, &headers).ok()))
        .await
        .ok()
        .flatten()?;
    if !(session.has_scope("access:write") && session.has_scope("orchestration:read")) {
        return None;
    }
    let holder = match &session.proof_key {
        Some(key) => format!("dpop:{key}"),
        None => session.session_id.clone(),
    };
    let token = state.mcp_oauth.csrf_token(&holder, authorization);
    Some((token, session.scopes))
}

pub(crate) fn read_json_payload(headers: &HeaderMap, body: &[u8]) -> Result<Value, Response> {
    if let Some(refused) = content_type_refused(headers, Payload::Json) {
        return Err(refused);
    }
    serde_json::from_slice(body).map_err(|_| schema_error())
}

async fn approval(state: &SharedState, headers: &HeaderMap, body: &[u8]) -> Response {
    let payload = match read_json_payload(headers, body) {
        Ok(payload) => payload,
        Err(response) => return response,
    };
    let Some(request) = decode_authorization_request(&payload) else {
        return schema_error();
    };
    let urls = request_urls(headers);
    let authorization = match forwarded(state, &urls, &request) {
        Ok(authorization) => authorization,
        Err(response) => return response,
    };
    let session = approving_session(state, headers, &authorization).await;
    let redirect_host = url::Url::parse(&authorization.redirect_uri)
        .map(|url| host(&url))
        .unwrap_or_default();
    let environment_host = url::Url::parse(&urls.issuer)
        .map(|url| host(&url))
        .unwrap_or_default();
    let mut details = json!({
        "clientName": authorization.client.name,
        "redirectHost": redirect_host,
        "environmentHost": environment_host,
    });
    // A managed policy's ceiling: the page loads without the server's config.
    if let Some((organization, ceiling)) = crate::host::managed_policy::runtime_mode_ceiling() {
        details["runtimeModeCeiling"] =
            json!({"organization": organization, "maxRuntimeMode": ceiling});
    }
    if let Some((csrf, scopes)) = session {
        details["csrfToken"] = json!(csrf);
        details["oneClickAccess"] = json!(
            ACCESS_LEVELS
                .iter()
                .filter(|access| mcp_client_scopes(access)
                    .iter()
                    .all(|scope| scopes.iter().any(|held| held == scope)))
                .collect::<Vec<_>>()
        );
    }
    no_store(json_response(StatusCode::OK, &details))
}

/// `timingSafeEqualBase64Url`: both canonical unpadded base64url, and the same bytes.
fn base64url_equal(left: &str, right: &str) -> bool {
    let (Ok(a), Ok(b)) = (URL_SAFE_NO_PAD.decode(left), URL_SAFE_NO_PAD.decode(right)) else {
        return false;
    };
    URL_SAFE_NO_PAD.encode(&a) == left
        && URL_SAFE_NO_PAD.encode(&b) == right
        && a.len() == b.len()
        && a.iter().zip(&b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

/// `MCP_APPROVAL_CODE_PREFIXES`: the word an approval code starts with for each access level.
pub(crate) fn approval_prefix(access: &str) -> Option<&'static str> {
    Some(match access {
        "read-only" => "READ",
        "approval-required" => "SUPERVISED",
        "auto-accept-edits" => "EDITS",
        "auto" => "AUTO",
        "full-access" => "FULL",
        _ => return None,
    })
}

/// `parseMcpApprovalCode`: an access level's prefix and a pairing code.
fn parse_mcp_approval_code(code: &str) -> Option<(&'static str, String)> {
    let (prefix, token) = code.trim().split_once('-')?;
    let access = match prefix.to_ascii_uppercase().as_str() {
        "READ" => "read-only",
        "SUPERVISED" => "approval-required",
        "EDITS" => "auto-accept-edits",
        "AUTO" => "auto",
        "FULL" => "full-access",
        _ => return None,
    };
    let token = token.to_ascii_uppercase();
    if token.len() != 12
        || !token
            .bytes()
            .all(|b| auth::PAIRING_CODE_ALPHABET.contains(&b))
    {
        return None;
    }
    let prefix = match access {
        "read-only" => "READ",
        "approval-required" => "SUPERVISED",
        "auto-accept-edits" => "EDITS",
        "auto" => "AUTO",
        _ => "FULL",
    };
    Some((access, format!("{prefix}-{token}")))
}

/// `EnvironmentAuth.consumeMcpApprovalCode`: spends a pairing code that grants every scope of
/// `access`; an approval code's own level wins.
fn consume_mcp_approval_code(
    connection: &rusqlite::Connection,
    code: &str,
    access: &str,
    peer_link: bool,
) -> Result<String, &'static str> {
    const UNKNOWN: &str = "That pairing code is unknown, expired, or already used.";
    const SCOPE: &str = "That pairing code cannot grant this access. It has not been used, so choose an access level it grants, or create a code with the standard scopes.";
    let compact: String = code
        .chars()
        .filter(|c| !c.is_whitespace() && *c != '-')
        .collect();
    let is_pairing_code = compact.len() == 12
        && compact
            .bytes()
            .all(|b| auth::PAIRING_CODE_ALPHABET.contains(&b.to_ascii_uppercase()));
    let credential = if is_pairing_code {
        compact.to_ascii_uppercase()
    } else {
        parse_mcp_approval_code(code).map_or_else(|| code.to_owned(), |(_, code)| code)
    };
    let required = Value::from(mcp_client_scopes(access)).to_string();
    let kind = if peer_link { "peer-link:" } else { "" };
    let allowed = format!("{MCP_APPROVAL_SUBJECT_PREFIX}{kind}{access}");
    let now = crate::time::now_iso();
    let consumed: Option<(String, String)> = connection
        .query_row(
            "UPDATE auth_pairing_links SET consumed_at = ?1
             WHERE credential = ?2 AND revoked_at IS NULL AND consumed_at IS NULL
               AND expires_at > ?1
               AND (subject NOT LIKE 'mcp-approval:%' OR subject = ?3)
               AND proof_key_thumbprint IS NULL
               AND (requires_connect_approval = 0
                 OR proof_key_thumbprint IN (SELECT proof_key_thumbprint FROM auth_connect_devices))
               AND NOT EXISTS (SELECT 1 FROM json_each(?4) AS required
                 WHERE required.value NOT IN (SELECT value FROM json_each(auth_pairing_links.scopes)))
             RETURNING subject, method",
            params![now, credential, allowed, required],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()
        .map_err(|_| "The code could not be checked. Try again.")?;
    if let Some((subject, method)) = consumed {
        if method != "one-time-token" && method != "reusable-dev-token" {
            return Err("That is not a one-time pairing code.");
        }
        let level = subject
            .strip_prefix(MCP_APPROVAL_SUBJECT_PREFIX)
            .filter(|level| ACCESS_LEVELS.contains(level));
        return Ok(level.unwrap_or(access).to_owned());
    }
    let matching: Option<PairingLinkRow> = connection
        .query_row(
            "SELECT revoked_at, consumed_at, expires_at, proof_key_thumbprint, scopes
                 FROM auth_pairing_links WHERE credential = ?1",
            [&credential],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                ))
            },
        )
        .optional()
        .map_err(|_| "The code could not be checked. Try again.")?;
    let Some((revoked, consumed, expires_at, proof_key, scopes)) = matching else {
        return Err(UNKNOWN);
    };
    let expired = crate::time::parse_iso(&expires_at).is_none_or(|at| at <= crate::time::now_ms());
    if revoked.is_some() || consumed.is_some() || expired || proof_key.is_some() {
        return Err(UNKNOWN);
    }
    let granted: Vec<String> = serde_json::from_str(&scopes).unwrap_or_default();
    if !mcp_client_scopes(access)
        .iter()
        .all(|scope| granted.iter().any(|held| held == scope))
    {
        return Err(SCOPE);
    }
    Err(UNKNOWN)
}

fn random_code() -> String {
    let mut bytes = [0u8; 32];
    getrandom::fill(&mut bytes).expect("system randomness");
    URL_SAFE_NO_PAD.encode(bytes)
}

async fn decision(state: &SharedState, headers: &HeaderMap, body: &[u8]) -> Response {
    let payload = match read_json_payload(headers, body) {
        Ok(payload) => payload,
        Err(response) => return response,
    };
    let Some(request) = payload
        .get("authorization")
        .and_then(decode_authorization_request)
    else {
        return schema_error();
    };
    let decision = &payload["decision"];
    let access = decision.get("access").and_then(Value::as_str);
    // `AuthMcpApprovalDecision`: tagged by `_tag`; a code is trimmed and non-empty.
    let decided = match decision.get("_tag").and_then(Value::as_str) {
        Some("deny") if decision.is_object() => Decided::Deny,
        Some("pairing-code") if access.is_some_and(|a| ACCESS_LEVELS.contains(&a)) => {
            match decision.get("code").and_then(Value::as_str).map(js_trim) {
                Some(code) if !code.is_empty() => Decided::PairingCode(code.to_owned()),
                _ => return schema_error(),
            }
        }
        Some("browser-session") if access.is_some_and(|a| ACCESS_LEVELS.contains(&a)) => {
            match decision.get("csrfToken").and_then(Value::as_str) {
                Some(token) => Decided::BrowserSession(token.to_owned()),
                None => return schema_error(),
            }
        }
        _ => return schema_error(),
    };
    let urls = request_urls(headers);
    let authorization = match forwarded(state, &urls, &request) {
        Ok(authorization) => authorization,
        Err(response) => return response,
    };
    let access = access.unwrap_or_default().to_owned();
    let result = match decided {
        Decided::Deny => Ok(redirect_with(
            &authorization.redirect_uri,
            &[
                ("error", Some("access_denied")),
                ("state", authorization.state.as_deref()),
                ("iss", Some(&authorization.issuer)),
            ],
        )),
        decided => approve(state, headers, &authorization, decided, access).await,
    };
    no_store(match result {
        Ok(redirect_to) => json_response(StatusCode::OK, &json!({"redirectTo": redirect_to})),
        Err(message) => approval_error(&message),
    })
}

enum Decided {
    Deny,
    PairingCode(String),
    BrowserSession(String),
}

async fn approve(
    state: &SharedState,
    headers: &HeaderMap,
    authorization: &Authorization,
    decided: Decided,
    access: String,
) -> Result<String, String> {
    if authorization.client.peer_link
        && let Some(denial) = crate::host::managed_policy::links_disabled()
    {
        return Err(denial.to_owned());
    }
    // Read before the approver is checked: a "revoke all others" ends this sign-in whether it
    // lands before the check or after the code is handed out.
    let approved_at = auth::OTHER_SESSION_REVOCATIONS.load(Ordering::SeqCst);
    let access = match decided {
        Decided::PairingCode(code) => {
            if authorization.client.peer_link && parse_mcp_approval_code(&code).is_some() {
                return Err("Linking needs a plain pairing code, not an app approval code.".into());
            }
            let requested = access.clone();
            let peer_link = authorization.client.peer_link;
            let inner = state.clone();
            let consumed = state
                .write(move |connection| {
                    let consumed =
                        consume_mcp_approval_code(connection, &code, &requested, peer_link);
                    if consumed.is_ok() {
                        inner.auth.notify_access_changed();
                    }
                    Ok(consumed)
                })
                .await
                .map_err(|_| "The code could not be checked. Try again.".to_owned())?;
            consumed.map_err(str::to_owned)?
        }
        Decided::BrowserSession(token) => {
            let session = approving_session(state, headers, authorization).await;
            let allowed = session.is_some_and(|(csrf, scopes)| {
                base64url_equal(&token, &csrf)
                    && mcp_client_scopes(&access)
                        .iter()
                        .all(|scope| scopes.iter().any(|held| held == scope))
            });
            if !allowed {
                return Err(
                    "Your session cannot approve this request. Enter a pairing code instead."
                        .into(),
                );
            }
            access
        }
        Decided::Deny => unreachable!("denials never reach approve"),
    };
    let code = random_code();
    let now = crate::time::now_ms();
    {
        let mut codes = state.mcp_oauth.codes.lock().expect("mcp oauth codes");
        codes.retain(|_, pending| pending.expires_at_ms > now);
        codes.insert(
            code.clone(),
            PendingCode {
                client_id: authorization.client.client_id.clone(),
                client_name: authorization.client.name.clone(),
                peer_link: authorization.client.peer_link,
                redirect_uri: authorization.redirect_uri.clone(),
                code_challenge: authorization.code_challenge.clone(),
                resource: authorization.resource.clone(),
                access,
                approved_at_revocation_count: approved_at,
                expires_at_ms: now + AUTHORIZATION_CODE_TTL_MS,
            },
        );
    }
    Ok(redirect_with(
        &authorization.redirect_uri,
        &[
            ("code", Some(&code)),
            ("state", authorization.state.as_deref()),
            ("iss", Some(&authorization.issuer)),
        ],
    ))
}

/// A form body as the HTTP API decodes it; a field the schema reads may appear only once.
fn read_form(
    headers: &HeaderMap,
    body: &[u8],
    fields: &[&str],
) -> Result<HashMap<String, String>, Response> {
    if let Some(refused) = content_type_refused(headers, Payload::Form) {
        return Err(refused);
    }
    let mut form = HashMap::new();
    for (key, value) in url::form_urlencoded::parse(body) {
        if fields.contains(&key.as_ref())
            && form.insert(key.into_owned(), value.into_owned()).is_some()
        {
            return Err(schema_error());
        }
    }
    Ok(form)
}

fn token_error(error: &str, description: &str) -> Response {
    json_response(
        StatusCode::BAD_REQUEST,
        &json!({"error": error, "error_description": description}),
    )
}

fn pkce_verifies(verifier: &str, challenge: &str) -> bool {
    let valid = (43..=128).contains(&verifier.len())
        && verifier
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~'));
    valid && base64url_equal(&URL_SAFE_NO_PAD.encode(Sha256::digest(verifier)), challenge)
}

async fn token(
    state: &SharedState,
    peer: Option<SocketAddr>,
    headers: &HeaderMap,
    body: &[u8],
) -> Response {
    let form = match read_form(
        headers,
        body,
        &[
            "grant_type",
            "code",
            "redirect_uri",
            "client_id",
            "code_verifier",
            "resource",
        ],
    ) {
        Ok(form) => form,
        Err(response) => return response,
    };
    no_store(exchange_code(state, peer, headers, &form).await)
}

async fn exchange_code(
    state: &SharedState,
    peer: Option<SocketAddr>,
    headers: &HeaderMap,
    form: &HashMap<String, String>,
) -> Response {
    const INVALID_GRANT: &str = "The authorization code is invalid or expired.";
    let field = |key: &str| form.get(key).map(String::as_str);
    if field("grant_type") != Some("authorization_code") {
        return token_error(
            "unsupported_grant_type",
            "Only authorization_code is supported.",
        );
    }
    let present = |key: &str| field(key).filter(|value| !value.is_empty());
    let (Some(code), Some(redirect_uri), Some(client_id), Some(verifier)) = (
        present("code"),
        present("redirect_uri"),
        present("client_id"),
        present("code_verifier"),
    ) else {
        return token_error(
            "invalid_request",
            "code, redirect_uri, client_id and code_verifier are required.",
        );
    };
    if state.mcp_oauth.parse_client_id(client_id).is_none() {
        return token_error("invalid_client", "The client is unknown.");
    }
    // A presented code is spent even when a later check fails (RFC 6749 §4.1.2).
    let pending = state
        .mcp_oauth
        .codes
        .lock()
        .expect("mcp oauth codes")
        .remove(code);
    let urls = request_urls(headers);
    let now = crate::time::now_ms();
    let Some(pending) = pending.filter(|pending| {
        pending.expires_at_ms > now
            && pending.client_id == client_id
            && pending.redirect_uri == redirect_uri
            && pending.resource == urls.resource
            && same_resource(&urls, field("resource"))
            && pkce_verifies(verifier, &pending.code_challenge)
            && !(pending.peer_link && crate::host::managed_policy::links_disabled().is_some())
    }) else {
        return token_error("invalid_grant", INVALID_GRANT);
    };
    let client = auth::ClientMetadata {
        label: Some(pending.client_name.clone()),
        device_type: Some("bot".into()),
        ..auth::client_metadata(headers, peer.map(|peer| peer.ip()), None, None, None)
    };
    let scopes: Vec<String> = mcp_client_scopes(&pending.access)
        .into_iter()
        .map(str::to_owned)
        .collect();
    let inner = state.clone();
    let issued_scopes = scopes.clone();
    let issued = state
        .write(move |connection| {
            if auth::OTHER_SESSION_REVOCATIONS.load(Ordering::SeqCst)
                != pending.approved_at_revocation_count
            {
                return Ok(None);
            }
            inner
                .auth
                .issue(
                    connection,
                    &NewSession {
                        subject: MCP_CLIENT_SUBJECT,
                        scopes: &issued_scopes,
                        method: SessionMethod::Bearer,
                        client: &client,
                        runtime_mode_ceiling: (pending.access != "read-only")
                            .then_some(pending.access.as_str()),
                        peer_link: pending.peer_link,
                        proof_key: None,
                        ttl_ms: None,
                    },
                )
                .map(Some)
        })
        .await;
    match issued {
        Ok(Some(issued)) => json_response(
            StatusCode::OK,
            &json!({
                "access_token": issued.token,
                "token_type": "Bearer",
                "expires_in": ((issued.expires_at_ms - now).max(0)) / 1000,
                "scope": scopes.join(" "),
            }),
        ),
        Ok(None) => token_error("invalid_grant", INVALID_GRANT),
        Err(_) => token_error("invalid_grant", "The session could not be issued."),
    }
}

async fn revoke(state: &SharedState, headers: &HeaderMap, body: &[u8]) -> Response {
    let form = match read_form(headers, body, &["token", "token_type_hint"]) {
        Ok(form) => form,
        Err(response) => return response,
    };
    // RFC 7009 §2.2: an unknown or already revoked token gets the same 200 as a revoked one.
    if let Some(token) = form.get("token").cloned() {
        let inner = state.clone();
        let _ = state
            .write(move |connection| {
                let Ok(session) = inner.auth.verify_session_token(connection, &token) else {
                    return Ok(());
                };
                if session.subject != MCP_CLIENT_SUBJECT
                    || session.method != SessionMethod::Bearer.as_str()
                {
                    return Ok(());
                }
                let revoked = connection.execute(
                    "UPDATE auth_sessions SET revoked_at = ?1
                     WHERE session_id = ?2 AND revoked_at IS NULL",
                    params![crate::time::now_iso(), session.session_id],
                )?;
                if revoked > 0 {
                    inner.auth.notify_access_changed();
                }
                Ok(())
            })
            .await;
    }
    no_store(empty(StatusCode::OK))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redirects_set_parameters_like_url_search_params() {
        assert_eq!(
            redirect_with(
                "https://app.example/cb?x=a%20b&state=old&state=older",
                &[("code", Some("c d")), ("state", Some("s/1")), ("iss", None)],
            ),
            "https://app.example/cb?x=a+b&state=s%2F1&code=c+d"
        );
        assert!(redirect_matches(
            "http://127.0.0.1:9/cb",
            "http://127.0.0.1:1234/cb"
        ));
        assert!(!redirect_matches(
            "https://a.example:9/cb",
            "https://a.example:10/cb"
        ));
    }
}
