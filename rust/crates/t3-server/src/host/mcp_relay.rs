//! Labs MCP gateway (`McpGateway`, `McpGatewayHttp`, `mcpGatewayPolicy`, `McpSignInNotices`):
//! agents reach the HTTP MCP servers T3 signed in to through T3's own endpoint, `/mcp/up/<name>`.
//! Provider config holds only that URL and the session's T3 bearer; T3 adds the upstream's token
//! on the last hop. Only the bytes pass through, so foreign payloads and SSE reach the agent as
//! the upstream sent them.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

use axum::Router;
use axum::body::Body;
use axum::extract::{Request, State};
use axum::http::{HeaderMap, HeaderName, HeaderValue, Method, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::any;
use serde_json::{Map, Value, json};
use tokio::sync::Notify;

use super::mcp_client_oauth::{self as oauth, Server};
use super::mcp_gateway::{REFERENCE, credential_destination};
use crate::SharedState;
use crate::mcp::sessions::McpTools;

pub const PATH_PREFIX: &str = "/mcp/up/";
/// JSON-RPC requests are small; a body past this is not one an MCP client sends.
const MAX_REQUEST_BYTES: usize = 8 * 1024 * 1024;
const SESSION_HEADER: &str = "mcp-session-id";
const MAX_FALLBACK_ASSIGNMENT_VARS: usize = 8;

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// A one-shot signal (`Deferred<void>`): done once, awaited by any number of relays.
#[derive(Default)]
pub struct Epoch {
    done: AtomicBool,
    notify: Notify,
}

impl Epoch {
    fn fire(&self) {
        self.done.store(true, Ordering::SeqCst);
        self.notify.notify_waiters();
    }

    fn is_done(&self) -> bool {
        self.done.load(Ordering::SeqCst)
    }

    async fn wait(&self) {
        loop {
            let notified = self.notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if self.is_done() {
                return;
            }
            notified.await;
        }
    }
}

struct Binding {
    /// The provider session credential the routed URLs were issued with.
    credential_id: String,
    provider_instance_id: String,
    /// HTTP servers the gateway may sign in to, as configured, secrets materialized.
    candidates: BTreeMap<String, Value>,
    /// The subset the session was pointed at the gateway for.
    routed: HashSet<String>,
    /// Upstream MCP session ids each routed server issued to this credential.
    sessions: Arc<Mutex<HashMap<String, HashSet<String>>>>,
    /// Routed servers T3 holds no usable grant for, as the relay last found.
    sign_in_required: Arc<Mutex<HashSet<String>>>,
    /// Done once the binding is replaced or revoked; open relays end with it.
    revoked: Arc<Epoch>,
}

/// What a session credential holds to one server.
pub struct Route {
    pub upstream: Server,
    epochs: [Arc<Epoch>; 3],
    sessions: Arc<Mutex<HashMap<String, HashSet<String>>>>,
    sign_in_required: Arc<Mutex<HashSet<String>>>,
}

impl Route {
    /// Completes when the route stops being authorized: revoked, replaced, or settings changed.
    async fn ended(&self) {
        let [a, b, c] = &self.epochs;
        tokio::select! {
            () = a.wait() => {}
            () = b.wait() => {}
            () = c.wait() => {}
        }
    }

    fn active(&self) -> bool {
        !self.epochs.iter().any(|epoch| epoch.is_done())
    }

    fn owns_session(&self, id: &str) -> bool {
        lock(&self.sessions)
            .get(&self.upstream.name)
            .is_some_and(|ids| ids.contains(id))
    }

    fn claim_session(&self, id: &str) {
        lock(&self.sessions)
            .entry(self.upstream.name.clone())
            .or_default()
            .insert(id.to_owned());
    }

    fn drop_session(&self, id: &str) {
        if let Some(ids) = lock(&self.sessions).get_mut(&self.upstream.name) {
            ids.remove(id);
        }
    }

    fn set_sign_in_required(&self, required: bool) {
        let mut set = lock(&self.sign_in_required);
        if required {
            set.insert(self.upstream.name.clone());
        } else {
            set.remove(&self.upstream.name);
        }
    }
}

/// `McpGateway`: each thread's routes, by thread.
pub struct Gateway {
    bindings: Mutex<HashMap<String, Binding>>,
    policy: Mutex<Arc<Epoch>>,
    servers: Mutex<HashMap<String, Arc<Epoch>>>,
}

impl Default for Gateway {
    fn default() -> Self {
        Self {
            bindings: Mutex::default(),
            policy: Mutex::new(Arc::default()),
            servers: Mutex::default(),
        }
    }
}

/// What `route` needs from a prepared session.
pub struct RouteInput<'a> {
    pub enabled: bool,
    pub provider_instance_id: &'a str,
    pub thread_id: &'a str,
    pub credential_id: &'a str,
    /// T3's own MCP endpoint, `…/mcp`.
    pub endpoint: &'a str,
    pub authorization_header: &'a str,
    pub secrets_dir: &'a Path,
}

fn server_of(value: &Value) -> Server {
    Server {
        name: value["name"].as_str().unwrap_or_default().to_owned(),
        transport: value["transport"].clone(),
    }
}

/// A server the gateway may sign in to: HTTP at an address a credential may go to.
fn is_upstream(transport: &Value) -> bool {
    transport["type"] == "http"
        && credential_destination(transport["url"].as_str().unwrap_or_default()).is_some()
}

/// With the gateway on, every server the provider keeps for itself still loses a client secret
/// from settings: T3 alone decides where that may be sent.
fn without_configured_secret(mut server: Value) -> Value {
    if server["transport"]["type"] == "http"
        && let Some(oauth) = server["transport"]
            .get_mut("oauth")
            .and_then(Value::as_object_mut)
    {
        oauth.remove("clientSecret");
    }
    server
}

impl Gateway {
    fn end(bindings: Vec<Binding>) {
        for binding in bindings {
            binding.revoked.fire();
        }
    }

    fn remove_where(&self, drop: impl Fn(&str, &Binding) -> bool) {
        let removed: Vec<Binding> = {
            let mut map = lock(&self.bindings);
            let ids: Vec<String> = map
                .iter()
                .filter(|(id, binding)| drop(id, binding))
                .map(|(id, _)| id.clone())
                .collect();
            ids.iter().filter_map(|id| map.remove(id)).collect()
        };
        Self::end(removed);
    }

    /// Records the thread's upstreams and returns its tools with every server T3 holds a sign-in
    /// for pointed at the gateway. Off, the tools come back unchanged.
    pub fn route(&self, input: &RouteInput<'_>, tools: McpTools) -> McpTools {
        if !input.enabled {
            self.forget_thread(input.thread_id);
            return tools;
        }
        let mut candidates = BTreeMap::new();
        let mut routed = HashSet::new();
        let mut servers = Vec::new();
        for server in tools.servers {
            if !is_upstream(&server["transport"]) {
                servers.push(without_configured_secret(server));
                continue;
            }
            let name = server["name"].as_str().unwrap_or_default().to_owned();
            candidates.insert(name.clone(), server["transport"].clone());
            if !oauth::holds_token(input.secrets_dir, &server_of(&server)) {
                servers.push(without_configured_secret(server));
                continue;
            }
            routed.insert(name.clone());
            servers.push(json!({
                "name": name,
                "transport": {
                    "type": "http",
                    "url": format!("{}/up/{name}", input.endpoint),
                    "headers": [{"name": "Authorization", "value": input.authorization_header,
                        "sensitive": true}],
                },
            }));
        }
        let displaced = {
            let mut map = lock(&self.bindings);
            let same = map.get(input.thread_id).is_some_and(|previous| {
                previous.credential_id == input.credential_id
                    && previous.provider_instance_id == input.provider_instance_id
                    && previous.routed == routed
                    && previous.candidates == candidates
            });
            if same {
                None
            } else {
                map.insert(
                    input.thread_id.to_owned(),
                    Binding {
                        credential_id: input.credential_id.to_owned(),
                        provider_instance_id: input.provider_instance_id.to_owned(),
                        candidates,
                        routed,
                        sessions: Arc::default(),
                        sign_in_required: Arc::default(),
                        revoked: Arc::default(),
                    },
                )
            }
        };
        // A changed or raced route ends the displaced binding's relays immediately.
        Self::end(displaced.into_iter().collect());
        McpTools { servers, ..tools }
    }

    /// A server T3 itself signs in to for this thread's gateway sessions on this provider.
    pub fn sign_in_target(&self, thread_id: &str, instance_id: &str, name: &str) -> Option<Server> {
        let map = lock(&self.bindings);
        let binding = map.get(thread_id)?;
        if binding.provider_instance_id != instance_id {
            return None;
        }
        binding.candidates.get(name).map(|transport| Server {
            name: name.to_owned(),
            transport: transport.clone(),
        })
    }

    /// The route a session credential holds to a server; `None` refuses the request.
    fn upstream(&self, thread_id: &str, credential_id: &str, name: &str) -> Option<Route> {
        let map = lock(&self.bindings);
        let binding = map.get(thread_id)?;
        // A credential the thread has since replaced reaches nothing, even while it resolves.
        if binding.credential_id != credential_id || !binding.routed.contains(name) {
            return None;
        }
        let transport = binding.candidates.get(name)?.clone();
        Some(Route {
            upstream: Server {
                name: name.to_owned(),
                transport,
            },
            epochs: [
                binding.revoked.clone(),
                lock(&self.policy).clone(),
                self.server_epoch(name),
            ],
            sessions: binding.sessions.clone(),
            sign_in_required: binding.sign_in_required.clone(),
        })
    }

    fn server_epoch(&self, name: &str) -> Arc<Epoch> {
        lock(&self.servers)
            .entry(name.to_owned())
            .or_default()
            .clone()
    }

    /// Whether the thread's routed server waits on a T3 sign-in.
    pub fn sign_in_required(&self, thread_id: &str, name: &str) -> bool {
        lock(&self.bindings).get(thread_id).is_some_and(|binding| {
            binding.routed.contains(name) && lock(&binding.sign_in_required).contains(name)
        })
    }

    /// Whether the thread's current route sends this server through the gateway.
    pub fn routes(&self, thread_id: &str, name: &str) -> bool {
        lock(&self.bindings)
            .get(thread_id)
            .is_some_and(|binding| binding.routed.contains(name))
    }

    pub fn forget_thread(&self, thread_id: &str) {
        self.remove_where(|candidate, _| candidate == thread_id);
    }

    pub fn revoke_credential(&self, credential_id: &str) {
        self.remove_where(|_, binding| binding.credential_id == credential_id);
    }

    /// Ends every open relay so the next request is checked against current settings.
    pub fn policy_changed(&self) {
        let ended = std::mem::take(&mut *lock(&self.policy));
        ended.fire();
    }

    /// Ends open relays to one server, such as after T3 signs out of it.
    pub fn server_changed(&self, name: &str) {
        if let Some(ended) = lock(&self.servers).remove(name) {
            ended.fire();
        }
    }

    /// Threads whose current route offers this server, routed through T3 or not yet.
    pub fn threads_offering(&self, name: &str) -> Vec<String> {
        lock(&self.bindings)
            .iter()
            .filter(|(_, binding)| binding.candidates.contains_key(name))
            .map(|(id, _)| id.clone())
            .collect()
    }
}

/// Whether `value` is `template` with each `${NAME}` filled in, one name always the same text,
/// with the variables in `empty` unset or empty (their fallback, or nothing).
fn assignment_matches(template: &str, empty: &HashSet<&str>, value: &str) -> bool {
    let captures: Vec<regex::Captures<'_>> = REFERENCE.captures_iter(template).collect();
    let with_fallback: HashSet<&str> = captures
        .iter()
        .filter(|c| c.get(2).is_some())
        .map(|c| c.get(1).map_or("", |m| m.as_str()))
        .collect();
    let mut names: Vec<&str> = Vec::new();
    let mut pattern = String::from("^");
    let mut last = 0;
    for capture in &captures {
        let whole = capture.get(0).expect("match");
        let name = capture.get(1).map_or("", |m| m.as_str());
        pattern.push_str(&fancy_regex::escape(&template[last..whole.start()]));
        if empty.contains(name) {
            pattern.push_str(&fancy_regex::escape(
                capture.get(2).map_or("", |m| m.as_str()),
            ));
        } else if let Some(seen) = names.iter().position(|known| *known == name) {
            pattern.push_str(&format!("(?:\\{})", seen + 1));
        } else {
            names.push(name);
            // Set, such a variable is never empty: empty takes the fallback, which `empty` covers.
            pattern.push_str(if with_fallback.contains(name) {
                "([\\s\\S]+?)"
            } else {
                "([\\s\\S]*?)"
            });
        }
        last = whole.end();
    }
    pattern.push_str(&fancy_regex::escape(&template[last..]));
    pattern.push('$');
    fancy_regex::Regex::new(&pattern)
        .ok()
        .and_then(|regex| regex.is_match(value).ok())
        .unwrap_or(false)
}

/// `fillsTemplate`.
fn fills_template(template: &str, value: &str) -> bool {
    if !template.contains("${") {
        return template == value;
    }
    let captures: Vec<regex::Captures<'_>> = REFERENCE.captures_iter(template).collect();
    if captures.is_empty() {
        return template == value;
    }
    let mut fallback_vars: Vec<&str> = Vec::new();
    for capture in &captures {
        let name = capture.get(1).map_or("", |m| m.as_str());
        if capture.get(2).is_some() && !fallback_vars.contains(&name) {
            fallback_vars.push(name);
        }
    }
    // Every variable set is always tried. Past the limit the unset combinations are not, so such
    // a route is revoked rather than kept on a looser match.
    if assignment_matches(template, &HashSet::new(), value) {
        return true;
    }
    if fallback_vars.len() > MAX_FALLBACK_ASSIGNMENT_VARS {
        return false;
    }
    for mask in 1..(1usize << fallback_vars.len()) {
        let empty: HashSet<&str> = fallback_vars
            .iter()
            .enumerate()
            .filter(|(bit, _)| mask & (1 << bit) != 0)
            .map(|(_, name)| *name)
            .collect();
        if assignment_matches(template, &empty, value) {
            return true;
        }
    }
    false
}

/// `expandsTo`: whether a routed config is the configured one with its references expanded.
fn expands_to(configured: &Value, routed: &Value) -> bool {
    match (configured, routed) {
        (Value::String(template), Value::String(value)) => fills_template(template, value),
        (Value::String(_), _) => false,
        (Value::Array(left), Value::Array(right)) => {
            left.len() == right.len() && left.iter().zip(right).all(|(l, r)| expands_to(l, r))
        }
        (Value::Array(_), _) => false,
        (Value::Object(left), Value::Object(right)) => {
            left.len() == right.len()
                && left.iter().all(|(key, value)| {
                    right.get(key).is_some_and(|other| expands_to(value, other))
                })
        }
        (Value::Object(_), _) => false,
        (left, right) => left == right,
    }
}

/// A thread's `projectId` and `toolOverrides`, from the projection.
pub async fn thread_shell(state: &SharedState, thread_id: &str) -> Option<(String, Option<Value>)> {
    let id = thread_id.to_owned();
    state
        .read(move |connection| {
            use rusqlite::OptionalExtension;
            connection
                .query_row(
                    "SELECT project_id, payload_json FROM orchestration_v2_projection_threads
                     WHERE thread_id = ?1",
                    [&id],
                    |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
                )
                .optional()
        })
        .await
        .ok()
        .flatten()
        .map(|(project, payload)| {
            let thread: Value = serde_json::from_str(&payload).unwrap_or_default();
            (project, thread.get("toolOverrides").cloned())
        })
}

fn configured(
    settings: &Map<String, Value>,
    thread: Option<&(String, Option<Value>)>,
    name: &str,
) -> Option<Value> {
    if settings.get("mcpGatewayEnabled") != Some(&json!(true)) {
        return None;
    }
    let (project, overrides) = thread?;
    let transport =
        super::tools_list::agent_server(settings, Some(project), overrides.as_ref(), name)?;
    (transport["type"] == "http").then_some(transport)
}

/// `gatewayStillAllows`: current settings still give the thread this server, configured exactly
/// as it was routed with, secrets included. `settings` has its secrets read back.
pub fn still_allows(
    settings: &Map<String, Value>,
    thread: Option<&(String, Option<Value>)>,
    upstream: &Server,
) -> bool {
    configured(settings, thread, &upstream.name)
        .is_some_and(|transport| expands_to(&transport, &upstream.transport))
}

/// `gatewayCandidate`: the server the gateway would route this thread to under current settings,
/// references still unexpanded.
pub fn candidate(
    settings: &Map<String, Value>,
    thread: Option<&(String, Option<Value>)>,
    name: &str,
) -> Option<Server> {
    configured(settings, thread, name).map(|transport| Server {
        name: name.to_owned(),
        transport,
    })
}

/// `McpSignInNotices.announce`: a Sign in notice on the thread's live run for a server T3 holds
/// no usable grant for; once per run, and never for one the user turned off unless `requested`
/// (an agent just added it for the user).
pub async fn announce(state: &SharedState, thread_id: &str, server: &str, requested: bool) {
    if !requested
        && state
            .host
            .settings
            .get()
            .get("dismissedMcpSignIns")
            .and_then(Value::as_array)
            .is_some_and(|dismissed| dismissed.iter().any(|name| name == server))
    {
        return;
    }
    let id = thread_id.to_owned();
    let run: Option<Value> = state
        .read(move |connection| {
            use rusqlite::OptionalExtension;
            connection
                .query_row(
                    "SELECT payload_json FROM orchestration_v2_projection_runs
                     WHERE thread_id = ?1 AND status IN ('running', 'waiting')
                       AND json_extract(payload_json, '$.providerThreadId') IS NOT NULL
                     ORDER BY ordinal DESC LIMIT 1",
                    [&id],
                    |row| row.get::<_, String>(0),
                )
                .optional()
        })
        .await
        .ok()
        .flatten()
        .and_then(|text| serde_json::from_str(&text).ok());
    let Some(run) = run else {
        return;
    };
    let run_id = run["id"].as_str().unwrap_or_default();
    let now = crate::time::now_iso();
    let kind = if requested {
        "requested-sign-in"
    } else {
        "sign-in"
    };
    let (title, message, sign_in) = if requested {
        (
            format!("Sign in to {server}"),
            format!("Sign in to {server} to finish setting it up."),
            json!({"server": server, "requested": true}),
        )
    } else {
        (
            format!("MCP server {server} needs a sign-in"),
            format!("Sign in to {server} in T3 Code for the agent to use it."),
            json!({"server": server}),
        )
    };
    let node = run["rootNodeId"].as_str();
    let event = crate::orchestration::sink::Event::new(
        thread_id,
        "turn-item.updated",
        &now,
        json!({
            "id": crate::orchestration::ids::run_signal_item(
                run_id,
                &crate::orchestration::ids::enc(&format!("mcp-gateway-{kind}:{server}")),
            ),
            "threadId": thread_id,
            "runId": run_id,
            "nodeId": run["rootNodeId"],
            "providerThreadId": run["providerThreadId"],
            "providerTurnId": null,
            "nativeItemRef": null,
            "parentItemId": null,
            "ordinal": 0,
            "status": "completed",
            "title": title,
            "startedAt": now,
            "completedAt": now,
            "updatedAt": now,
            "type": "system_notice",
            "message": message,
            "mcpSignIn": sign_in,
        }),
    )
    .run(Some(run_id))
    .node(node)
    .instance(run["providerInstanceId"].as_str());
    if let Err(error) = state
        .orchestrator
        .engine
        .write(vec![event], Vec::new())
        .await
    {
        eprintln!("mcp-gateway.sign-in-notice-failed thread={thread_id} server={server}: {error}");
    }
}

pub fn routes() -> Router<SharedState> {
    Router::new()
        .route("/mcp/up/", any(relay))
        .route("/mcp/up/{*name}", any(relay))
}

fn empty(status: StatusCode) -> Response {
    status.into_response()
}

fn refuse(status: StatusCode, error: &str, message: String) -> Response {
    (
        status,
        [(header::CACHE_CONTROL, "no-store")],
        axum::Json(json!({"error": error, "message": message})),
    )
        .into_response()
}

fn is_forwarded_request_header(name: &str) -> bool {
    name == "accept"
        || name == "content-type"
        || name == "last-event-id"
        || (name.starts_with("mcp-") && name != SESSION_HEADER)
}

fn is_forwarded_response_header(name: &str) -> bool {
    name == "content-type" || name.starts_with("mcp-")
}

/// The messages a client opens a session with, before it calls anything.
fn is_handshake(body: &[u8]) -> bool {
    serde_json::from_slice::<Value>(body)
        .ok()
        .and_then(|message| message.get("method")?.as_str().map(str::to_owned))
        .is_some_and(|method| method == "initialize" || method == "server/discover")
}

fn bearer(headers: &HeaderMap) -> String {
    headers
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| {
            let (scheme, token) = value.trim().split_once(' ')?;
            scheme
                .eq_ignore_ascii_case("bearer")
                .then(|| token.trim().to_owned())
        })
        .unwrap_or_default()
}

fn header_text<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers.get(name).and_then(|value| value.to_str().ok())
}

async fn still_allowed(state: &SharedState, thread_id: &str, upstream: &Server) -> bool {
    let thread = thread_shell(state, thread_id).await;
    still_allows(
        &state.host.settings.get_hydrated(),
        thread.as_ref(),
        upstream,
    )
}

fn client() -> Option<reqwest::Client> {
    // A redirect would carry the token to an address nobody configured.
    crate::http_client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .ok()
}

enum Outcome<T> {
    Done(T),
    Ended,
}

/// Runs `work` unless the route ends first.
async fn while_routed<T>(route: &Route, work: impl Future<Output = T>) -> Outcome<T> {
    tokio::select! {
        value = work => Outcome::Done(value),
        () = route.ended() => Outcome::Ended,
    }
}

/// `/mcp/up/<name>`: a verbatim relay to the upstream a session was routed to.
#[allow(clippy::too_many_lines)]
async fn relay(State(state): State<SharedState>, request: Request) -> Response {
    let (parts, body) = request.into_parts();
    let headers = parts.headers;
    // The transport allows no browser Origin; refuse it before credentials.
    if headers.contains_key(header::ORIGIN) {
        return empty(StatusCode::FORBIDDEN);
    }
    let name = parts
        .uri
        .path()
        .strip_prefix(PATH_PREFIX)
        .unwrap_or_default()
        .to_owned();
    if name.is_empty() || name.contains('/') {
        return empty(StatusCode::NOT_FOUND);
    }
    let method = parts.method;
    if method != Method::POST && method != Method::GET && method != Method::DELETE {
        return (
            StatusCode::METHOD_NOT_ALLOWED,
            [(header::ALLOW, "GET, POST, DELETE")],
        )
            .into_response();
    }
    // Only a provider session's own credential: outside MCP clients and linked environments
    // authenticate to /mcp, never to a user's upstreams.
    let token = bearer(&headers);
    let Some(scope) = state.auth.thread_credentials.resolve(&token) else {
        eprintln!("mcp-gateway.refused server={name} reason=credential");
        return (
            StatusCode::UNAUTHORIZED,
            [
                (header::CACHE_CONTROL, "no-store"),
                (header::WWW_AUTHENTICATE, "Bearer error=\"invalid_token\""),
            ],
            axum::Json(json!({
                "error": "invalid_mcp_credential",
                "message": "A valid T3 Code MCP credential is required.",
            })),
        )
            .into_response();
    };
    let gateway = &state.orchestrator.providers.mcp.gateway;
    let route = gateway.upstream(&scope.thread_id, &scope.provider_session_id, &name);
    let allowed = match &route {
        Some(route) => still_allowed(&state, &scope.thread_id, &route.upstream).await,
        None => false,
    };
    let Some(route) = route.filter(|_| allowed) else {
        eprintln!(
            "mcp-gateway.refused thread={} server={name}",
            scope.thread_id
        );
        return empty(StatusCode::NOT_FOUND);
    };
    // An upstream session belongs to the credential it was created for; an unknown one is
    // answered as expired, so the agent starts its own.
    let session_id = header_text(&headers, SESSION_HEADER).map(str::to_owned);
    if session_id
        .as_deref()
        .is_some_and(|id| !route.owns_session(id))
    {
        return empty(StatusCode::NOT_FOUND);
    }
    let mut payload: Option<Vec<u8>> = None;
    if method == Method::POST {
        let declared: f64 = header_text(&headers, "content-length")
            .unwrap_or("0")
            .trim()
            .parse()
            .unwrap_or(f64::NAN);
        if declared > MAX_REQUEST_BYTES as f64 {
            return empty(StatusCode::PAYLOAD_TOO_LARGE);
        }
        match axum::body::to_bytes(body, MAX_REQUEST_BYTES).await {
            Ok(bytes) => payload = Some(bytes.to_vec()),
            Err(_) => return empty(StatusCode::PAYLOAD_TOO_LARGE),
        }
    }
    let mut forwarded: Vec<(String, String)> = Vec::new();
    for (key, value) in &headers {
        if is_forwarded_request_header(key.as_str())
            && let Ok(value) = value.to_str()
        {
            forwarded.push((key.as_str().to_owned(), value.to_owned()));
        }
    }
    if let Some(id) = &session_id {
        forwarded.push((SESSION_HEADER.to_owned(), id.clone()));
    }
    // The configured Authorization must not outlive the token.
    let configured: Vec<(String, String)> =
        super::agent_tools::variable_record(&route.upstream.transport["headers"])
            .into_iter()
            .filter(|(key, _)| !key.eq_ignore_ascii_case("authorization"))
            .map(|(key, value)| (key, value.as_str().unwrap_or_default().to_owned()))
            .collect();
    let Some(http) = client() else {
        return refuse(
            StatusCode::BAD_GATEWAY,
            "mcp_upstream_unreachable",
            "The MCP server couldn't be reached.".into(),
        );
    };
    let url = route.upstream.transport["url"]
        .as_str()
        .unwrap_or_default()
        .to_owned();
    let content_type = header_text(&headers, "content-type")
        .unwrap_or("application/json")
        .to_owned();
    let send = |token: String| {
        let mut outgoing = http.request(method.clone(), &url);
        let mut names: Vec<String> = Vec::new();
        // Later entries win, as in a record spread.
        let mut merged: Vec<(String, String)> = Vec::new();
        for (key, value) in configured.iter().chain(forwarded.iter()) {
            let lower = key.to_lowercase();
            if let Some(at) = names.iter().position(|known| *known == lower) {
                merged[at].1.clone_from(value);
            } else {
                names.push(lower);
                merged.push((key.clone(), value.clone()));
            }
        }
        for (key, value) in merged {
            outgoing = outgoing.header(key, value);
        }
        outgoing = outgoing.bearer_auth(token);
        if let Some(body) = &payload {
            outgoing = outgoing
                .header(header::CONTENT_TYPE, content_type.clone())
                .body(body.clone());
        }
        outgoing.send()
    };
    let secrets_dir = state.config.secrets_dir();
    // A handshake that fails is the provider's startup failure, which its adapter shows; a later
    // call fails mid-turn, where only T3 can ask.
    let handshake = payload.as_deref().is_none_or(is_handshake);
    let sign_in_required = || async {
        route.set_sign_in_required(true);
        if !handshake {
            announce(&state, &scope.thread_id, &name, false).await;
        }
        refuse(
            StatusCode::UNAUTHORIZED,
            "mcp_sign_in_required",
            format!("Sign in to {name} in T3 Code, then try again."),
        )
    };
    let authorized = || async {
        let current = state.auth.thread_credentials.resolve(&token);
        current.is_some_and(|current| {
            current.provider_session_id == scope.provider_session_id
                && current.thread_id == scope.thread_id
        }) && route.active()
            && still_allowed(&state, &scope.thread_id, &route.upstream).await
    };
    let unreachable = || {
        eprintln!("mcp-gateway.upstream-failed");
        refuse(
            StatusCode::BAD_GATEWAY,
            "mcp_upstream_unreachable",
            "The MCP server couldn't be reached.".into(),
        )
    };
    let Outcome::Done(first) =
        while_routed(&route, oauth::access_token(&secrets_dir, &route.upstream)).await
    else {
        return empty(StatusCode::NOT_FOUND);
    };
    let Some(first) = first else {
        return sign_in_required().await;
    };
    if !authorized().await {
        return empty(StatusCode::NOT_FOUND);
    }
    let Outcome::Done(sent) = while_routed(&route, send(first.clone())).await else {
        return empty(StatusCode::NOT_FOUND);
    };
    let Ok(mut response) = sent else {
        return unreachable();
    };
    if response.status() == StatusCode::UNAUTHORIZED {
        // The upstream may have revoked it early: refresh once, then ask for a new sign-in.
        let Outcome::Done(next) = while_routed(
            &route,
            oauth::access_token_after(&secrets_dir, &route.upstream, &first),
        )
        .await
        else {
            return empty(StatusCode::NOT_FOUND);
        };
        let Some(next) = next.filter(|next| *next != first) else {
            return sign_in_required().await;
        };
        if !authorized().await {
            return empty(StatusCode::NOT_FOUND);
        }
        let Outcome::Done(retried) = while_routed(&route, send(next)).await else {
            return empty(StatusCode::NOT_FOUND);
        };
        let Ok(retried) = retried else {
            return unreachable();
        };
        response = retried;
        if response.status() == StatusCode::UNAUTHORIZED {
            return sign_in_required().await;
        }
    }
    let status = response.status();
    if status.is_redirection() {
        eprintln!(
            "mcp-gateway.refused thread={} server={name} reason=upstream_redirect",
            scope.thread_id
        );
        return refuse(
            StatusCode::BAD_GATEWAY,
            "mcp_upstream_redirect",
            format!("{name} answered with a redirect."),
        );
    }
    let ok = status.as_u16() < 300;
    if ok {
        if let Some(issued) = response
            .headers()
            .get(SESSION_HEADER)
            .and_then(|v| v.to_str().ok())
        {
            route.claim_session(issued);
        }
        route.set_sign_in_required(false);
        if method == Method::DELETE
            && let Some(id) = &session_id
        {
            route.drop_session(id);
        }
    }
    let mut out = Response::builder().status(status.as_u16());
    // Event streams must reach the agent as they arrive, not after compression buffers them.
    out = out.header(header::CACHE_CONTROL, "no-store, no-transform");
    // A streamed response without its own type goes out as bytes, as Node's stream response.
    if !response.headers().contains_key(header::CONTENT_TYPE) {
        out = out.header(header::CONTENT_TYPE, "application/octet-stream");
    }
    for (key, value) in response.headers() {
        if is_forwarded_response_header(key.as_str())
            && let (Ok(key), Ok(value)) = (
                HeaderName::from_bytes(key.as_str().as_bytes()),
                HeaderValue::from_bytes(value.as_bytes()),
            )
        {
            out = out.header(key, value);
        }
    }
    // Revoking the credential or changing settings ends a stream already open.
    let route = Arc::new(route);
    let stream =
        futures_util::stream::unfold((response, route), |(mut response, route)| async move {
            let chunk = tokio::select! {
                chunk = response.chunk() => chunk,
                () = route.ended() => return None,
            };
            match chunk {
                Ok(Some(bytes)) => Some((Ok::<_, std::io::Error>(bytes), (response, route))),
                Ok(None) => None,
                Err(error) => Some((Err(std::io::Error::other(error)), (response, route))),
            }
        });
    out.body(Body::from_stream(stream))
        .unwrap_or_else(|_| empty(StatusCode::BAD_GATEWAY))
}

/// Settings changes end open relays; their next request is checked against the new settings.
pub fn watch_policy(state: &SharedState) {
    let mut changes = state.host.settings.subscribe();
    let state = state.clone();
    tokio::spawn(async move {
        loop {
            match changes.recv().await {
                Ok(_) | Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                    state.orchestrator.providers.mcp.gateway.policy_changed();
                }
                Err(tokio::sync::broadcast::error::RecvError::Closed) => return,
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn routes_hold_only_expansions_of_their_configured_values() {
        assert!(fills_template("https://x/${A}/y", "https://x/abc/y"));
        assert!(fills_template("${A}-${A}", "q-q"));
        assert!(!fills_template("${A}-${A}", "q-r"));
        assert!(fills_template("Bearer ${T:-dflt}", "Bearer dflt"));
        assert!(fills_template("Bearer ${T:-dflt}", "Bearer zz"));
        assert!(!fills_template("Bearer ${T:-dflt}", "Basic zz"));
        assert!(fills_template("${A}1", "x1"));
        assert!(fills_template("plain", "plain"));
        assert!(!fills_template("plain", "plainer"));
    }
}
