//! `McpClientOAuth`: T3 Code signs the environment's MCP servers in itself and keeps the tokens in
//! its secret store (`secrets/mcp-client-oauth-<hash>.bin`, plain JSON in a 0600 file, as Node
//! writes it), so a home moves between the two servers with its sign-ins.

use std::collections::HashMap;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};

use base64::Engine as _;
use serde_json::{Map, Value, json};
use sha2::Digest as _;

use super::mcp_gateway::{credential_destination, same_identifier};
use crate::secrets::SecretStore;

/// Safe to show: never carries a URL with a code, a token or a secret.
#[derive(Debug, Clone)]
pub struct OAuthError {
    pub detail: String,
    /// T3 refused where the server sends its sign-in; no other client may sign it in either.
    pub untrusted: bool,
    /// The authorization server refused the grant; retrying won't help.
    pub rejected: bool,
}

/// `ResolvedMcpServer`: a configured server, `${NAME}` references expanded, secrets read back.
#[derive(Debug, Clone)]
pub struct Server {
    pub name: String,
    pub transport: Value,
}

impl Server {
    fn url(&self) -> Option<&str> {
        (self.transport["type"] == "http")
            .then(|| self.transport["url"].as_str())
            .flatten()
    }

    fn oauth(&self) -> Option<&Map<String, Value>> {
        (self.transport["type"] == "http")
            .then(|| self.transport.get("oauth")?.as_object())
            .flatten()
    }

    fn configured_secret(&self) -> Option<String> {
        self.oauth()?
            .get("clientSecret")?
            .get("value")?
            .as_str()
            .filter(|value| !value.is_empty())
            .map(str::to_owned)
    }

    fn fail(&self, detail: impl Into<String>) -> OAuthError {
        OAuthError {
            detail: detail.into(),
            untrusted: false,
            rejected: false,
        }
    }

    fn refuse_trust(&self) -> OAuthError {
        OAuthError {
            detail: format!(
                "{} sends its sign-in to a server it doesn't trust. Set its OAuth issuer and token endpoint to trust them.",
                self.name
            ),
            untrusted: true,
            rejected: false,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
struct StoredToken {
    access_token: String,
    refresh_token: Option<String>,
    /// Epoch milliseconds.
    expires_at: Option<f64>,
    token_endpoint: String,
    client_id: String,
    issued_client_secret: Option<String>,
    configured_client: Option<bool>,
    issuer: String,
    basic_auth: Option<bool>,
    resource: String,
    url: String,
}

/// A JS number as `JSON.stringify` writes it: integers without a fraction.
fn js_number(value: f64) -> Value {
    if value.fract() == 0.0 && value.abs() < 9_007_199_254_740_992.0 {
        json!(value as i64)
    } else {
        json!(value)
    }
}

impl StoredToken {
    /// Schema field order, which is how Node's encoder writes it.
    fn encode(&self) -> String {
        let mut out = Map::new();
        out.insert("accessToken".into(), json!(self.access_token));
        if let Some(token) = &self.refresh_token {
            out.insert("refreshToken".into(), json!(token));
        }
        if let Some(at) = self.expires_at {
            out.insert("expiresAt".into(), js_number(at));
        }
        out.insert("tokenEndpoint".into(), json!(self.token_endpoint));
        out.insert("clientId".into(), json!(self.client_id));
        if let Some(secret) = &self.issued_client_secret {
            out.insert("issuedClientSecret".into(), json!(secret));
        }
        if let Some(configured) = self.configured_client {
            out.insert("configuredClient".into(), json!(configured));
        }
        out.insert("issuer".into(), json!(self.issuer));
        if let Some(basic) = self.basic_auth {
            out.insert("basicAuth".into(), json!(basic));
        }
        out.insert("resource".into(), json!(self.resource));
        out.insert("url".into(), json!(self.url));
        Value::Object(out).to_string()
    }

    fn decode(bytes: &[u8]) -> Option<Self> {
        let Value::Object(object) = serde_json::from_slice(bytes).ok()? else {
            return None;
        };
        let required = |key: &str| object.get(key)?.as_str().map(str::to_owned);
        // An optional key, when present, must have its type.
        fn optional<T>(
            object: &Map<String, Value>,
            key: &str,
            read: impl Fn(&Value) -> Option<T>,
        ) -> Option<Option<T>> {
            match object.get(key) {
                None => Some(None),
                Some(value) => read(value).map(Some),
            }
        }
        let text = |value: &Value| value.as_str().map(str::to_owned);
        Some(Self {
            access_token: required("accessToken")?,
            refresh_token: optional(&object, "refreshToken", text)?,
            expires_at: optional(&object, "expiresAt", Value::as_f64)?,
            token_endpoint: required("tokenEndpoint")?,
            client_id: required("clientId")?,
            issued_client_secret: optional(&object, "issuedClientSecret", text)?,
            configured_client: optional(&object, "configuredClient", Value::as_bool)?,
            issuer: required("issuer")?,
            basic_auth: optional(&object, "basicAuth", Value::as_bool)?,
            resource: required("resource")?,
            url: required("url")?,
        })
    }
}

#[derive(Debug, Clone)]
struct Discovery {
    issuer: String,
    authorization_endpoint: String,
    token_endpoint: String,
    registration_endpoint: Option<String>,
    scopes: Vec<String>,
    basic_auth_only: bool,
}

#[derive(Debug, Clone)]
struct PendingSignIn {
    /// Stands in for the attempt's identity: a newer one has another.
    attempt: u64,
    started_at: Instant,
    configured_client: bool,
    state: String,
    verifier: String,
    redirect_uri: String,
    client_id: String,
    issued_client_secret: Option<String>,
    discovery: Discovery,
    url: String,
}

const REFRESH_MARGIN_MS: f64 = 5.0 * 60_000.0;
const PENDING_TTL: Duration = Duration::from_secs(10 * 60);
/// RFC 6749 token error codes; anything else an upstream sends is not shown.
const OAUTH_ERROR_CODES: [&str; 9] = [
    "invalid_request",
    "invalid_client",
    "invalid_grant",
    "unauthorized_client",
    "unsupported_grant_type",
    "invalid_scope",
    "access_denied",
    "server_error",
    "temporarily_unavailable",
];
const DISCOVERY_TTL: Duration = Duration::from_secs(10 * 60);
/// Metadata and token responses are small JSON; a larger body is not one T3 will hold.
const MAX_RESPONSE_BYTES: usize = 256 * 1024;
const REQUEST_TIMEOUT: Duration = Duration::from_secs(15);

static PENDING: LazyLock<Mutex<HashMap<String, PendingSignIn>>> = LazyLock::new(Default::default);
static ATTEMPTS: AtomicU64 = AtomicU64::new(0);
type DiscoveryCache = HashMap<String, (Instant, Option<Discovery>)>;
static DISCOVERED: LazyLock<Mutex<DiscoveryCache>> = LazyLock::new(Default::default);
/// Per server, so one slow sign-in server never holds another server's requests.
static LOCKS: LazyLock<Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>> =
    LazyLock::new(Default::default);
/// Grants a refresh rotated that couldn't be saved yet; they stay authoritative until saved.
static UNSAVED: LazyLock<Mutex<HashMap<String, StoredToken>>> = LazyLock::new(Default::default);
/// Sign-outs per server, so a start that began before one never publishes its attempt.
static SIGN_OUTS: LazyLock<Mutex<HashMap<String, u64>>> = LazyLock::new(Default::default);

fn lock_for(key: &str) -> Arc<tokio::sync::Mutex<()>> {
    LOCKS
        .lock()
        .expect("oauth locks")
        .entry(key.to_owned())
        .or_default()
        .clone()
}

/// Name and URL: two projects can give one name different servers, each with its own grant.
fn key_of(server: &Server) -> String {
    let digest = sha2::Sha256::digest(format!(
        "{}\0{}",
        server.name,
        server.url().unwrap_or_default()
    ));
    let hex: String = digest.iter().map(|byte| format!("{byte:02x}")).collect();
    format!("mcp-client-oauth-{}", &hex[..32])
}

fn origin_of(text: &str) -> Option<String> {
    url::Url::parse(text)
        .ok()
        .map(|url| url.origin().ascii_serialization())
}

/// Where a client from settings may sign in: the issuer pinned in settings, else, when it has a
/// secret, only the server's own origin. Discovery alone never decides where a secret goes.
fn configured_issuer_allowed(server: &Server, issuer: &str) -> bool {
    if let Some(pinned) = server
        .oauth()
        .and_then(|oauth| oauth.get("issuer")?.as_str())
    {
        return same_identifier(pinned, issuer);
    }
    if server.configured_secret().is_none() || server.transport["type"] != "http" {
        return true;
    }
    origin_of(issuer) == server.url().and_then(origin_of)
}

/// A client secret from settings goes only to the issuer's own origin or the exact endpoint
/// pinned in settings; without one, the endpoint the issuer's verified metadata names is trusted.
fn token_endpoint_trusted(server: &Server, issuer: &str, endpoint: &str) -> bool {
    if let Some(pinned) = server
        .oauth()
        .and_then(|oauth| oauth.get("tokenEndpoint")?.as_str())
    {
        return url::Url::parse(pinned).is_ok_and(|url| url.as_str() == endpoint);
    }
    if server.configured_secret().is_none() {
        return true;
    }
    origin_of(endpoint) == origin_of(issuer)
}

/// A grant serves the client and endpoints it was issued for.
fn grant_matches(
    server: &Server,
    configured_client: bool,
    client_id: &str,
    issuer: &str,
    token_endpoint: &str,
) -> bool {
    if !token_endpoint_trusted(server, issuer, token_endpoint) {
        return false;
    }
    let configured = server.oauth();
    if !configured_client {
        return configured.is_none();
    }
    configured.and_then(|oauth| oauth.get("clientId")?.as_str()) == Some(client_id)
        && configured_issuer_allowed(server, issuer)
}

fn discovery_from(
    issuer: &str,
    protected: Option<&Map<String, Value>>,
    auth_server: Option<&Map<String, Value>>,
) -> Option<Discovery> {
    let auth_server = auth_server?;
    // The metadata must name the issuer it was fetched for (RFC 8414 §3.3).
    let named = auth_server.get("issuer")?.as_str()?;
    if !same_identifier(named, issuer) {
        return None;
    }
    let endpoint = |key: &str| {
        auth_server
            .get(key)
            .and_then(Value::as_str)
            .and_then(credential_destination)
            .map(|url| url.to_string())
    };
    let authorization_endpoint = endpoint("authorization_endpoint")?;
    let token_endpoint = endpoint("token_endpoint")?;
    let scopes = protected
        .and_then(|p| p.get("scopes_supported")?.as_array())
        .map(|scopes| {
            scopes
                .iter()
                .filter_map(|scope| scope.as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default();
    let methods = auth_server.get("token_endpoint_auth_methods_supported");
    // RFC 8414 §2: without the list, the server takes `client_secret_basic`.
    let basic_auth_only = match methods {
        None => true,
        Some(Value::Array(methods)) => {
            methods.contains(&json!("client_secret_basic"))
                && !methods.contains(&json!("client_secret_post"))
        }
        Some(_) => false,
    };
    Some(Discovery {
        issuer: issuer.to_owned(),
        authorization_endpoint,
        token_endpoint,
        registration_endpoint: endpoint("registration_endpoint"),
        scopes,
        basic_auth_only,
    })
}

fn client() -> reqwest::Client {
    crate::http_client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .expect("http client")
}

/// `readCapped`: the body as text, or `None` once it passes `MAX_RESPONSE_BYTES`.
async fn read_capped(mut response: reqwest::Response) -> Result<Option<String>, reqwest::Error> {
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await? {
        body.extend_from_slice(&chunk);
        if body.len() > MAX_RESPONSE_BYTES {
            return Ok(None);
        }
    }
    Ok(Some(String::from_utf8_lossy(&body).into_owned()))
}

struct Sent {
    status: u16,
    body: Option<Map<String, Value>>,
}

/// `send`: status and a JSON object body; redirects are never followed, so a token can't leave.
async fn send(request: reqwest::RequestBuilder) -> Option<Sent> {
    let exchange = async {
        let response = request
            .header("accept", "application/json")
            .send()
            .await
            .ok()?;
        let status = response.status().as_u16();
        let text = read_capped(response).await.ok()?;
        let body = text.and_then(|text| match serde_json::from_str(&text) {
            Ok(Value::Object(object)) => Some(object),
            _ => None,
        });
        Some(Sent { status, body })
    };
    tokio::time::timeout(REQUEST_TIMEOUT, exchange)
        .await
        .ok()
        .flatten()
}

async fn metadata(url: &str) -> Option<Map<String, Value>> {
    let sent = send(client().get(url)).await?;
    if sent.status == 200 { sent.body } else { None }
}

static CHALLENGE: LazyLock<regex::Regex> =
    LazyLock::new(|| regex::Regex::new(r#"(?i)resource_metadata="([^"]+)""#).expect("regex"));

/// Resource metadata named only in the 401 challenge (RFC 9728 §5.1), on the server's own origin.
async fn challenged_metadata(resource: &url::Url) -> Option<Map<String, Value>> {
    let response = tokio::time::timeout(REQUEST_TIMEOUT, client().get(resource.as_str()).send())
        .await
        .ok()?
        .ok()?;
    let challenge = response
        .headers()
        .get("www-authenticate")
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default()
        .to_owned();
    let status = response.status().as_u16();
    drop(response);
    let named = CHALLENGE.captures(&challenge)?.get(1)?.as_str().to_owned();
    let url = credential_destination(&named)?;
    if status != 401 || url.origin() != resource.origin() {
        return None;
    }
    metadata(url.as_str()).await
}

fn path_suffix(url: &url::Url) -> &str {
    if url.path() == "/" { "" } else { url.path() }
}

/// RFC 9728 resource metadata, then RFC 8414 server metadata; `None` when it takes no OAuth.
async fn discover(url: &str) -> Option<Discovery> {
    if let Some((at, value)) = DISCOVERED.lock().expect("discovery cache").get(url)
        && at.elapsed() < DISCOVERY_TTL
    {
        return value.clone();
    }
    let resource = credential_destination(url)?;
    let base = resource.origin().ascii_serialization();
    let mut protected = metadata(&format!(
        "{base}/.well-known/oauth-protected-resource{}",
        path_suffix(&resource)
    ))
    .await;
    if protected.is_none() {
        protected = metadata(&format!("{base}/.well-known/oauth-protected-resource")).await;
    }
    if protected.is_none() {
        protected = challenged_metadata(&resource).await;
    }
    let remember = |value: Option<Discovery>| {
        DISCOVERED
            .lock()
            .expect("discovery cache")
            .insert(url.to_owned(), (Instant::now(), value.clone()));
        value
    };
    // A resource document naming another resource describes some other server (RFC 9728 §3.3).
    if let Some(named) = protected.as_ref().and_then(|p| p.get("resource")?.as_str())
        && !same_identifier(named, url)
    {
        return remember(None);
    }
    let issuer_text = protected
        .as_ref()
        .and_then(|p| {
            p.get("authorization_servers")?
                .as_array()?
                .first()?
                .as_str()
        })
        .map_or_else(|| base.clone(), str::to_owned);
    let issuer = credential_destination(&issuer_text)?;
    let issuer_base = issuer.origin().ascii_serialization();
    let issuer_path = path_suffix(&issuer);
    let mut auth_server = metadata(&format!(
        "{issuer_base}/.well-known/oauth-authorization-server{issuer_path}"
    ))
    .await;
    if auth_server.is_none() {
        auth_server = metadata(&format!(
            "{issuer_base}/.well-known/openid-configuration{issuer_path}"
        ))
        .await;
    }
    // OpenID Connect Discovery appends to an issuer's path instead.
    if auth_server.is_none() && !issuer_path.is_empty() {
        auth_server = metadata(&format!(
            "{issuer_base}{issuer_path}/.well-known/openid-configuration"
        ))
        .await;
    }
    remember(discovery_from(
        issuer.as_str(),
        protected.as_ref(),
        auth_server.as_ref(),
    ))
}

fn read_stored(store: &SecretStore, server: &Server, key: &str) -> Option<StoredToken> {
    let held = UNSAVED.lock().expect("unsaved grants").get(key).cloned();
    let stored = match held {
        Some(token) => Some(token),
        None => store
            .get(key)
            .ok()
            .flatten()
            .and_then(|bytes| StoredToken::decode(&bytes)),
    }?;
    (Some(stored.url.as_str()) == server.url()
        && grant_matches(
            server,
            stored.configured_client == Some(true),
            &stored.client_id,
            &stored.issuer,
            &stored.token_endpoint,
        ))
    .then_some(stored)
}

fn forget(store: &SecretStore, key: &str) {
    UNSAVED.lock().expect("unsaved grants").remove(key);
    let _ = store.remove(key);
}

fn random_text(bytes: usize) -> String {
    let mut buffer = vec![0u8; bytes];
    getrandom::fill(&mut buffer).expect("random bytes");
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(buffer)
}

/// `encodeURIComponent`.
fn encode_uri_component(text: &str) -> String {
    let mut out = String::new();
    for byte in text.bytes() {
        if byte.is_ascii_alphanumeric() || b"-_.!~*'()".contains(&byte) {
            out.push(byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

struct Granted {
    access_token: String,
    refresh_token: Option<String>,
    expires_at: Option<f64>,
}

async fn token_request(
    server: &Server,
    endpoint: &str,
    form: &[(&str, &str)],
    client_id: &str,
    client_secret: Option<&str>,
    basic_auth_only: bool,
) -> Result<Granted, OAuthError> {
    let mut fields: Vec<(&str, &str)> = form.to_vec();
    fields.push(("client_id", client_id));
    let mut request = client().post(endpoint);
    if let Some(secret) = client_secret {
        if basic_auth_only {
            let credentials = format!(
                "{}:{}",
                encode_uri_component(client_id),
                encode_uri_component(secret)
            );
            request = request.header(
                "authorization",
                format!(
                    "Basic {}",
                    base64::engine::general_purpose::STANDARD.encode(credentials)
                ),
            );
        } else {
            fields.push(("client_secret", secret));
        }
    }
    let body = url::form_urlencoded::Serializer::new(String::new())
        .extend_pairs(fields)
        .finish();
    let request = request
        .header("content-type", "application/x-www-form-urlencoded")
        .body(body);
    let Some(response) = send(request).await else {
        return Err(server.fail(format!("Couldn't reach {}'s sign-in server.", server.name)));
    };
    let body = response.body.as_ref();
    let text = |key: &str| body.and_then(|b| b.get(key)?.as_str().map(str::to_owned));
    if response.status == 200
        && let Some(access_token) = text("access_token")
    {
        let expires_in = body
            .and_then(|b| b.get("expires_in"))
            .and_then(Value::as_f64);
        return Ok(Granted {
            access_token,
            refresh_token: text("refresh_token"),
            expires_at: expires_in.map(|seconds| crate::time::now_ms() as f64 + seconds * 1000.0),
        });
    }
    // The server's error code only: some descriptions echo the request.
    let code = text("error")
        .filter(|code| OAUTH_ERROR_CODES.contains(&code.as_str()))
        .unwrap_or_default();
    Err(OAuthError {
        rejected: matches!(response.status, 400 | 401) && code == "invalid_grant",
        untrusted: false,
        detail: if code == "invalid_client" {
            format!(
                "{} didn't accept the client. Check its client ID and secret.",
                server.name
            )
        } else {
            let shown = if code.is_empty() {
                String::new()
            } else {
                format!(" ({code})")
            };
            format!(
                "{} didn't accept the sign-in{shown}. Start again.",
                server.name
            )
        },
    })
}

async fn register(
    server: &Server,
    endpoint: &str,
    redirect_uri: &str,
) -> Result<(String, Option<String>), OAuthError> {
    let body = json!({
        "client_name": "T3 Code",
        "redirect_uris": [redirect_uri],
        "grant_types": ["authorization_code", "refresh_token"],
        "response_types": ["code"],
        "token_endpoint_auth_method": "none",
    })
    .to_string();
    let request = client()
        .post(endpoint)
        .header("content-type", "application/json")
        .body(body);
    let Some(response) = send(request).await else {
        return Err(server.fail(format!("Couldn't reach {}'s sign-in server.", server.name)));
    };
    let text = |key: &str| {
        response
            .body
            .as_ref()
            .and_then(|b| b.get(key)?.as_str().map(str::to_owned))
    };
    let Some(client_id) = text("client_id") else {
        return Err(server.fail(format!(
            "{} didn't register T3 Code as a client.",
            server.name
        )));
    };
    Ok((client_id, text("client_secret")))
}

/// The page to approve on. Its redirect is a loopback address the user pastes back.
pub async fn start(server: &Server) -> Result<String, OAuthError> {
    let key = key_of(server);
    let sign_outs_at_start = sign_outs(&key);
    let Some(url) = server.url().map(str::to_owned) else {
        return Err(server.fail(format!("{} runs locally; it has no sign-in.", server.name)));
    };
    let Some(discovery) = discover(&url).await else {
        return Err(server.fail(format!("{} doesn't offer an OAuth sign-in.", server.name)));
    };
    if !token_endpoint_trusted(server, &discovery.issuer, &discovery.token_endpoint) {
        return Err(server.refuse_trust());
    }
    // Nothing listens here: the user pastes back the address the browser was sent to.
    let mut port = [0u8; 4];
    getrandom::fill(&mut port).expect("random bytes");
    let port = 20_000 + u32::from_le_bytes(port) % 40_001;
    let redirect_uri = format!("http://127.0.0.1:{port}/callback");
    let registered = server
        .oauth()
        .and_then(|oauth| oauth.get("clientId")?.as_str())
        .map(str::to_owned);
    let (client_id, issued_client_secret) = if let Some(registered) = &registered {
        if !configured_issuer_allowed(server, &discovery.issuer) {
            return Err(server.refuse_trust());
        }
        (registered.clone(), None)
    } else if let Some(endpoint) = &discovery.registration_endpoint {
        register(server, endpoint, &redirect_uri).await?
    } else {
        return Err(server.fail(format!(
            "{} needs a client you register with it. Add its client ID (and secret) to the server.",
            server.name
        )));
    };
    let verifier = random_text(32);
    let state = random_text(16);
    let challenge = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .encode(sha2::Sha256::digest(verifier.as_bytes()));
    let scope = discovery.scopes.join(" ");
    let google = url::Url::parse(&discovery.authorization_endpoint)
        .ok()
        .and_then(|url| url.host_str().map(|host| host.ends_with("google.com")))
        .unwrap_or(false);
    let mut params: Vec<(&str, Option<&str>)> = vec![
        ("response_type", Some("code")),
        ("client_id", Some(&client_id)),
        ("redirect_uri", Some(&redirect_uri)),
        ("state", Some(&state)),
        ("code_challenge", Some(&challenge)),
        ("code_challenge_method", Some("S256")),
        ("resource", Some(&url)),
        (
            "scope",
            (!discovery.scopes.is_empty()).then_some(scope.as_str()),
        ),
    ];
    // Google issues a refresh token only when asked for offline access.
    if google {
        params.push(("access_type", Some("offline")));
        params.push(("prompt", Some("consent")));
    }
    let authorization_url =
        crate::mcp_oauth::redirect_with(&discovery.authorization_endpoint, &params);
    // Checked and published with nothing in between, so a sign-out can't land between the two.
    let mut pending = PENDING.lock().expect("pending sign-ins");
    if sign_outs(&key) != sign_outs_at_start {
        return Err(server.fail(format!("Start the sign-in to {} again.", server.name)));
    }
    pending.insert(
        key,
        PendingSignIn {
            attempt: ATTEMPTS.fetch_add(1, Ordering::Relaxed),
            started_at: Instant::now(),
            configured_client: registered.is_some(),
            state,
            verifier,
            redirect_uri,
            client_id,
            issued_client_secret,
            discovery,
            url,
        },
    );
    Ok(authorization_url)
}

fn sign_outs(key: &str) -> u64 {
    SIGN_OUTS
        .lock()
        .expect("sign-outs")
        .get(key)
        .copied()
        .unwrap_or(0)
}

fn pending_attempt(key: &str) -> Option<u64> {
    PENDING
        .lock()
        .expect("pending sign-ins")
        .get(key)
        .map(|pending| pending.attempt)
}

/// A newer attempt stored meanwhile stays: only this one goes.
fn drop_attempt(key: &str, attempt: Option<u64>) {
    let mut pending = PENDING.lock().expect("pending sign-ins");
    if pending.get(key).map(|p| p.attempt) == attempt {
        pending.remove(key);
    }
}

/// A pasted address may lack its scheme.
fn parse_pasted(text: &str) -> Option<url::Url> {
    let trimmed = crate::mcp_oauth::js_trim(text);
    [trimmed.to_owned(), format!("http://{trimmed}")]
        .iter()
        .find_map(|candidate| url::Url::parse(candidate).ok())
}

fn search(url: &url::Url, name: &str) -> Option<String> {
    url.query_pairs()
        .find(|(key, _)| key == name)
        .map(|(_, value)| value.into_owned())
}

pub async fn complete(
    secrets_dir: &Path,
    server: &Server,
    callback_url: &str,
) -> Result<(), OAuthError> {
    let key = key_of(server);
    let attempt = PENDING.lock().expect("pending sign-ins").get(&key).cloned();
    let fresh = attempt.as_ref().filter(|attempt| {
        attempt.started_at.elapsed() <= PENDING_TTL
            && Some(attempt.url.as_str()) == server.url()
            && grant_matches(
                server,
                attempt.configured_client,
                &attempt.client_id,
                &attempt.discovery.issuer,
                &attempt.discovery.token_endpoint,
            )
    });
    let Some(attempt) = fresh else {
        drop_attempt(&key, attempt.as_ref().map(|a| a.attempt));
        return Err(server.fail(format!("Start the sign-in to {} again.", server.name)));
    };
    let Some(callback) = parse_pasted(callback_url) else {
        return Err(
            server.fail("That isn't an address. Paste the whole address from your browser.")
        );
    };
    if format!(
        "{}{}",
        callback.origin().ascii_serialization(),
        callback.path()
    ) != attempt.redirect_uri
        || search(&callback, "state").as_deref() != Some(attempt.state.as_str())
    {
        return Err(server.fail(
            "That address isn't from this sign-in. Paste the address your browser went to after you approved.",
        ));
    }
    let Some(code) = search(&callback, "code") else {
        return Err(server.fail(
            if search(&callback, "error").as_deref() == Some("access_denied") {
                format!("The sign-in to {} was declined.", server.name)
            } else {
                format!("{} didn't finish the sign-in. Start again.", server.name)
            },
        ));
    };
    let secret = attempt.issued_client_secret.clone().or_else(|| {
        attempt
            .configured_client
            .then(|| server.configured_secret())
            .flatten()
    });
    let granted = token_request(
        server,
        &attempt.discovery.token_endpoint,
        &[
            ("grant_type", "authorization_code"),
            ("code", &code),
            ("redirect_uri", &attempt.redirect_uri),
            ("code_verifier", &attempt.verifier),
            ("resource", &attempt.url),
        ],
        &attempt.client_id,
        secret.as_deref(),
        attempt.discovery.basic_auth_only,
    )
    .await?;
    let grant = StoredToken {
        access_token: granted.access_token,
        refresh_token: granted.refresh_token,
        expires_at: granted.expires_at,
        token_endpoint: attempt.discovery.token_endpoint.clone(),
        client_id: attempt.client_id.clone(),
        issued_client_secret: attempt.issued_client_secret.clone(),
        configured_client: attempt.configured_client.then_some(true),
        issuer: attempt.discovery.issuer.clone(),
        basic_auth: attempt.discovery.basic_auth_only.then_some(true),
        resource: attempt.url.clone(),
        url: attempt.url.clone(),
    };
    // Under the refresh lock: a refresh already running must not overwrite the new grant. The
    // attempt must still be the current one, or a sign-out or a newer sign-in came meanwhile.
    let lock = lock_for(&key);
    let _held = lock.lock().await;
    if pending_attempt(&key) != Some(attempt.attempt) {
        return Err(server.fail(format!("Start the sign-in to {} again.", server.name)));
    }
    SecretStore::new(secrets_dir.to_owned())
        .set(&key, grant.encode().as_bytes())
        .map_err(|_| server.fail(format!("Couldn't save the sign-in to {}.", server.name)))?;
    UNSAVED.lock().expect("unsaved grants").remove(&key);
    drop_attempt(&key, Some(attempt.attempt));
    Ok(())
}

/// A token good for a few more minutes, refreshed when it isn't or when the upstream just refused
/// it; none once it can't be. Runs to the end even when its caller stops waiting, so a refresh
/// can't be abandoned between the issuer rotating the grant and its save.
async fn fresh_token(secrets_dir: &Path, server: &Server, refused: Option<&str>) -> Option<String> {
    let secrets_dir = secrets_dir.to_owned();
    let server = server.clone();
    let refused = refused.map(str::to_owned);
    tokio::spawn(async move {
        let key = key_of(&server);
        let lock = lock_for(&key);
        let _held = lock.lock().await;
        let store = SecretStore::new(secrets_dir);
        let token = read_stored(&store, &server, &key)?;
        if UNSAVED.lock().expect("unsaved grants").contains_key(&key)
            && store.set(&key, token.encode().as_bytes()).is_ok()
        {
            UNSAVED.lock().expect("unsaved grants").remove(&key);
        }
        let now = crate::time::now_ms() as f64;
        let rejected = refused.as_deref() == Some(token.access_token.as_str());
        if !rejected
            && token
                .expires_at
                .is_none_or(|at| at - now > REFRESH_MARGIN_MS)
        {
            return Some(token.access_token);
        }
        let Some(refresh_token) = token.refresh_token.clone() else {
            // A token that still works lasts until it expires; then the user signs in again.
            if !rejected && token.expires_at.is_some_and(|at| at > now) {
                return Some(token.access_token);
            }
            forget(&store, &key);
            return None;
        };
        let secret = token.issued_client_secret.clone().or_else(|| {
            (token.configured_client == Some(true))
                .then(|| server.configured_secret())
                .flatten()
        });
        let refreshed = token_request(
            &server,
            &token.token_endpoint,
            &[
                ("grant_type", "refresh_token"),
                ("refresh_token", &refresh_token),
                ("resource", &token.resource),
            ],
            &token.client_id,
            secret.as_deref(),
            token.basic_auth == Some(true),
        )
        .await;
        let refreshed = match refreshed {
            Ok(refreshed) => refreshed,
            Err(error) => {
                // The request took time: the old token must still be good now, not when it began.
                let after = crate::time::now_ms() as f64;
                let usable = !rejected && token.expires_at.is_some_and(|at| at > after);
                // Only a refused grant is forgotten; an outage keeps it for the next try.
                if error.rejected && !usable {
                    forget(&store, &key);
                }
                return usable.then_some(token.access_token);
            }
        };
        // A refresh without `expires_in` leaves no expiry, not the old token's.
        let next = StoredToken {
            access_token: refreshed.access_token,
            expires_at: refreshed.expires_at,
            refresh_token: refreshed.refresh_token.or(token.refresh_token.clone()),
            ..token
        };
        // The issuer may already have retired the old refresh token: until the new grant is
        // saved, it stays the one this process uses.
        if store.set(&key, next.encode().as_bytes()).is_ok() {
            UNSAVED.lock().expect("unsaved grants").remove(&key);
        } else {
            eprintln!("mcp-client-oauth.save-failed: {}", server.name);
            UNSAVED
                .lock()
                .expect("unsaved grants")
                .insert(key.clone(), next.clone());
        }
        Some(next.access_token)
    })
    .await
    .ok()
    .flatten()
}

/// `noSignIn`: it answers but offers no OAuth sign-in; `unreachable`: nothing answered.
/// `None` for a server with no address, which runs as a command.
pub async fn status(secrets_dir: &Path, server: &Server) -> Option<&'static str> {
    let url = server.url()?.to_owned();
    if fresh_token(secrets_dir, server, None).await.is_some() {
        return Some("signedIn");
    }
    if discover(&url).await.is_some() {
        return Some("signedOut");
    }
    // HEAD, since a GET to an MCP endpoint may open an event stream nobody reads.
    let answers = tokio::time::timeout(REQUEST_TIMEOUT, client().head(&url).send())
        .await
        .is_ok_and(|response| response.is_ok());
    if answers {
        return Some("noSignIn");
    }
    // Asked again next time, rather than reporting a server that's back as having no sign-in.
    DISCOVERED.lock().expect("discovery cache").remove(&url);
    Some("unreachable")
}

/// A token a request can carry now.
pub async fn access_token(secrets_dir: &Path, server: &Server) -> Option<String> {
    fresh_token(secrets_dir, server, None).await
}

/// [`access_token`] after the upstream refused `refused`: refreshed once if it is still stored.
pub async fn access_token_after(
    secrets_dir: &Path,
    server: &Server,
    refused: &str,
) -> Option<String> {
    fresh_token(secrets_dir, server, Some(refused)).await
}

/// Whether T3 holds a sign-in for this server at its current URL; reads only the store.
pub fn holds_token(secrets_dir: &Path, server: &Server) -> bool {
    let store = SecretStore::new(secrets_dir.to_owned());
    read_stored(&store, server, &key_of(server)).is_some_and(|token| {
        token.refresh_token.is_some()
            || token
                .expires_at
                .is_none_or(|at| at > crate::time::now_ms() as f64)
    })
}

/// Forgets T3's sign-in to the server, and any sign-in still waiting for its address.
pub async fn sign_out(secrets_dir: &Path, server: &Server) -> Result<(), OAuthError> {
    let key = key_of(server);
    let lock = lock_for(&key);
    let _held = lock.lock().await;
    *SIGN_OUTS
        .lock()
        .expect("sign-outs")
        .entry(key.clone())
        .or_insert(0) += 1;
    PENDING.lock().expect("pending sign-ins").remove(&key);
    // Unlike a lapsed grant's cleanup, a sign-out the user asked for must not pretend.
    SecretStore::new(secrets_dir.to_owned())
        .remove(&key)
        .map_err(|_| server.fail(format!("Couldn't sign out of {}.", server.name)))?;
    // Only now: if the removal failed, a rotated grant held here is still the current one.
    UNSAVED.lock().expect("unsaved grants").remove(&key);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Node's file for a grant reads back, and is written again byte for byte.
    #[test]
    fn stored_tokens_round_trip_nodes_format() {
        let node = r#"{"accessToken":"a","refreshToken":"r","expiresAt":1766150000123,"tokenEndpoint":"http://127.0.0.1:9/token","clientId":"c","issuedClientSecret":"s","issuer":"http://127.0.0.1:9/","basicAuth":true,"resource":"http://127.0.0.1:9/mcp","url":"http://127.0.0.1:9/mcp"}"#;
        let token = StoredToken::decode(node.as_bytes()).unwrap();
        assert_eq!(token.encode(), node);
        assert!(StoredToken::decode(br#"{"accessToken":"a"}"#).is_none());
        let server = Server {
            name: "linear".into(),
            transport: json!({"type": "http", "url": "https://mcp.linear.app/mcp"}),
        };
        assert_eq!(key_of(&server).len(), "mcp-client-oauth-".len() + 32);
    }
}
