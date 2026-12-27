//! `/mcp`: T3's MCP server (`apps/server/src/mcp/McpHttpServer.ts`): MCP over streamable HTTP
//! with JSON responses (`initialize`, `ping`, `tools/list`, `tools/call`). Two credentials reach
//! it: a launched agent's thread credential ([`sessions`], bound to one thread and its
//! capabilities), and an outside MCP client's session (OAuth, `t3 mcp-token` or another
//! environment's peer link), which acts on no thread.
//!
//! Every tool the TS server registers is listed from [`catalog`], byte for byte, to the same
//! callers ([`catalog::EnabledWhen`]); [`tools`] runs them.

use std::collections::{HashMap, HashSet};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use axum::Router;
use axum::extract::State;
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use base64::Engine as _;
use futures_util::future::BoxFuture;
use serde_json::{Value, json};

pub mod catalog;
pub mod client_input;
pub mod registry;
pub mod schema;
pub mod sessions;
pub mod string_rules;
pub mod token;
pub mod tools;

use crate::SharedState;
use crate::auth::{MCP_CLIENT_SUBJECT, SessionMethod, header as read_header};
use registry::ThreadCredential;

pub const MCP_PATH: &str = "/mcp";
/// `mcpProtocols`: the first is the fallback for a client offering an unknown version.
const PROTOCOL_VERSIONS: [&str; 2] = ["2025-06-18", "2026-07-28"];
/// The sessionless protocol, whose requests carry no `MCP-Session-Id`.
const STATELESS_PROTOCOL: &str = "2026-07-28";
/// The TS server reports its package version here.
const SERVER_INFO_VERSION: &str = "0.1.15";
/// Effect's `TOOL_ERROR_META_KEY`.
const TOOL_ERROR_META: &str = "website.effect/toolError";
/// `MCP_TOOL_EXPOSURE_HEADER` / `MCP_DIRECT_TOOLS_HEADER`.
const TOOL_EXPOSURE_HEADER: &str = "t3-tool-exposure";
const DIRECT_TOOLS_HEADER: &str = "t3-direct-tools";
/// `McpInvocationContext.ts`: what a linked environment's requests and their answers carry.
pub const MODE_LIMIT_HEADER: &str = "t3-mode-limit";
pub const SENDER_THREAD_HEADER: &str = "t3-sender-thread";
pub const LINK_LABEL_HEADER: &str = "t3-link-label";
pub const LINK_EXPIRES_AT_HEADER: &str = "t3-link-expires-at";
/// `CODEX_DIRECT_ONLY_T3_TOOLS`.
const CODEX_DIRECT_ONLY: [&str; 2] = ["t3_thread_wait", "delegate_task"];
/// `FORGE_LOOKUP_WAIT` and the per-thread cache's time to live.
const FORGE_LOOKUP_WAIT: Duration = Duration::from_secs(1);
const FORGE_CACHE_TTL: Duration = Duration::from_secs(60);

/// `T3CODE_HOSTED_APP_URL`'s origin, else app.t3.codes.
fn hosted_app_origin() -> String {
    std::env::var("T3CODE_HOSTED_APP_URL")
        .ok()
        .and_then(|value| {
            let url = url::Url::parse(value.trim()).ok()?;
            matches!(url.scheme(), "http" | "https").then(|| url.origin().ascii_serialization())
        })
        .unwrap_or_else(|| "https://app.t3.codes".to_owned())
}

/// The calling thread (`McpThreadCaller`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ThreadCaller {
    pub thread_id: String,
    pub provider_session_id: String,
    pub provider_instance_id: String,
    /// A delegated child task.
    pub subagent: bool,
}

/// An outside MCP client (`McpClientCaller`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ClientCaller {
    pub session_id: String,
    pub label: String,
    /// `read-only`, or the broadest runtime mode it was approved for.
    pub access: String,
    /// Another environment's peer link.
    pub linked: bool,
    /// Where this client's thread links open (`hostedAppUrlConfig`); none for a peer link.
    pub hosted_app_url: Option<String>,
    /// When a peer link's session ends unless it is used again (`T3-Link-Expires-At`).
    pub link_expires_at: Option<i64>,
    /// Narrower modes asked for on this request (`T3-Mode-Limit`): runtime, then interaction.
    pub narrowed_to: Option<(String, String)>,
    /// A linked environment's thread this request is made for (`T3-Sender-Thread`).
    pub sender_thread: Option<Value>,
}

/// What `/mcp` reads per request (`McpInvocationScope` flags).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Flags {
    /// Settings > Agent feedback mode; `off` hides `t3_feedback`.
    pub agent_feedback: String,
    pub workflows: bool,
    pub thread_groups: bool,
    /// `Some(false)` when the calling thread's project is on no forge T3 reads.
    pub forge: Option<bool>,
    /// False while a managed policy turns links off here.
    pub linked_environments: bool,
    /// Whether the calling thread was started through a link below full access.
    pub fenced: bool,
}

impl Default for Flags {
    fn default() -> Self {
        Self {
            agent_feedback: "off".into(),
            workflows: false,
            thread_groups: false,
            forge: None,
            linked_environments: true,
            fenced: false,
        }
    }
}

/// Who is calling (`McpInvocationScope`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Caller {
    /// The thread a launched agent's credential is bound to; `None` for an outside client.
    pub thread_id: Option<String>,
    /// `McpCapability` names the credential carries.
    pub capabilities: Vec<String>,
    pub thread: Option<ThreadCaller>,
    pub client: Option<ClientCaller>,
    pub flags: Flags,
    /// `t3-tool-exposure`: `deferred` or `deferred-proxy`.
    pub exposure: Option<String>,
    /// `t3-direct-tools: 1` (Codex's direct-only registration).
    pub direct_tools: bool,
    /// The origin this request reached.
    pub origin: Option<String>,
    /// What the calling client can be asked through during this call.
    pub input: client_input::InputSlot,
}

impl Caller {
    fn thread(credential: ThreadCredential) -> Self {
        Self {
            thread_id: Some(credential.thread_id.clone()),
            capabilities: credential.capabilities,
            thread: Some(ThreadCaller {
                thread_id: credential.thread_id,
                provider_session_id: credential.provider_session_id,
                provider_instance_id: credential.provider_instance_id,
                subagent: credential.subagent,
            }),
            client: None,
            flags: Flags::default(),
            exposure: None,
            direct_tools: false,
            origin: None,
            input: client_input::InputSlot::default(),
        }
    }

    fn client(client: ClientCaller) -> Self {
        Self {
            thread_id: None,
            capabilities: ["orchestration", "worktree", "pull-requests"]
                .map(str::to_owned)
                .to_vec(),
            thread: None,
            client: Some(client),
            flags: Flags::default(),
            exposure: None,
            direct_tools: false,
            origin: None,
            input: client_input::InputSlot::default(),
        }
    }

    /// `requireThreadMcpCapability`: the thread, when the caller is one holding `capability`.
    pub fn thread_with(&self, capability: &str) -> Option<&str> {
        self.thread_id
            .as_deref()
            .filter(|_| self.has_capability(capability))
    }

    fn link_expires_at(&self) -> Option<i64> {
        self.client
            .as_ref()
            .and_then(|client| client.link_expires_at)
    }

    pub fn has_capability(&self, capability: &str) -> bool {
        self.capabilities.iter().any(|c| c == capability)
    }

    /// `pendingUploadOwner` / `requestNamespace`.
    pub fn request_namespace(&self) -> String {
        match (&self.thread, &self.client) {
            (Some(thread), _) => thread.provider_session_id.clone(),
            (None, Some(client)) => format!("client:{}", client.session_id),
            (None, None) => String::new(),
        }
    }
}

pub struct ToolDef {
    pub name: &'static str,
    pub title: &'static str,
    pub description: &'static str,
    pub input_schema: Value,
    pub read_only: bool,
    pub destructive: bool,
    pub idempotent: bool,
    pub open_world: bool,
}

pub enum ToolOutput {
    Json(Value),
    /// Metadata as text and structured content, the PNG as an image block.
    Image {
        metadata: Value,
        png: Vec<u8>,
    },
    /// Content blocks of the tool's own, beside the structured result.
    Blocks {
        content: Vec<Value>,
        structured: Value,
    },
}

/// `Err` carries the tool's tagged failure.
pub type ToolResult = Result<ToolOutput, Value>;

pub struct Toolkit {
    pub tools: fn() -> Vec<ToolDef>,
    /// `McpSchema.EnabledWhen`: whether this caller may call the toolkit's tools.
    pub enabled: fn(&Caller) -> bool,
    /// `None` when the toolkit has no tool of that name.
    pub call: for<'a> fn(
        &'a SharedState,
        &'a Caller,
        &'a str,
        Value,
    ) -> BoxFuture<'a, Option<ToolResult>>,
}

const TOOLKITS: &[Toolkit] = &[crate::device::tools::TOOLKIT, tools::TOOLKIT];

/// `/mcp`'s per-server state: open sessions, the forge lookups `hiddenWithoutForge` reads, and
/// the tools each deferring provider session has loaded through `tool_search`.
#[derive(Default)]
pub struct McpState {
    /// Open sessions and the client capabilities each one's `initialize` gave.
    sessions: Mutex<HashMap<String, OpenSession>>,
    /// Server-to-client requests waiting for the client's reply.
    pending: std::sync::Arc<client_input::Pending>,
    forge: Mutex<HashMap<String, (Instant, bool)>>,
    loaded: Mutex<HashMap<String, HashSet<String>>>,
    /// Work this server's toolkits keep between calls (delegated tasks, scheduled tasks...).
    pub tools: tools::ToolState,
}

fn locked<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

impl McpState {
    /// `McpToolExposure.isListed`.
    fn is_listed(&self, provider_session_id: &str, tool: &str, mode: &str) -> bool {
        let direct = matches!(
            tool,
            "orchestrator_capabilities" | "delegate_task" | "task_status" | "tool_search"
        );
        if mode == "deferred-proxy" {
            return direct || tool == "tool_call";
        }
        direct
            || locked(&self.loaded)
                .get(provider_session_id)
                .is_some_and(|loaded| loaded.contains(tool))
    }

    /// Loads `names` for a deferring session (`McpToolExposure.load`); keeps the newest 256.
    pub fn load_tools(&self, provider_session_id: &str, names: &[String]) {
        let mut loaded = locked(&self.loaded);
        if loaded.len() >= 256
            && !loaded.contains_key(provider_session_id)
            && let Some(oldest) = loaded.keys().next().cloned()
        {
            loaded.remove(&oldest);
        }
        loaded
            .entry(provider_session_id.to_owned())
            .or_default()
            .extend(names.iter().cloned());
    }
}

pub fn routes() -> Router<SharedState> {
    Router::new().route(
        MCP_PATH,
        post(handle)
            .get(no_stream)
            .delete(end_session)
            .fallback(no_stream),
    )
}

/// No standalone server-initiated stream is offered: requests to the client ride on the stream
/// answering the call that asks them.
async fn no_stream(State(state): State<SharedState>, headers: HeaderMap) -> Response {
    if headers.contains_key(header::ORIGIN) {
        return StatusCode::FORBIDDEN.into_response();
    }
    let caller = match admit(&state, &headers).await {
        Ok(caller) => caller,
        Err(response) => return response,
    };
    with_link_expiry(
        (
            StatusCode::METHOD_NOT_ALLOWED,
            [(header::ALLOW, "POST, DELETE")],
        )
            .into_response(),
        caller.link_expires_at(),
    )
}

/// `allowSessionTermination`: DELETE ends a known session and leaves its requests unanswered.
async fn end_session(State(state): State<SharedState>, headers: HeaderMap) -> Response {
    if headers.contains_key(header::ORIGIN) {
        return StatusCode::FORBIDDEN.into_response();
    }
    let caller = match admit(&state, &headers).await {
        Ok(caller) => caller,
        Err(response) => return response,
    };
    with_link_expiry(terminate(&state, &headers), caller.link_expires_at())
}

fn terminate(state: &SharedState, headers: &HeaderMap) -> Response {
    let Some(id) = read_header(headers, "mcp-session-id").map(str::trim) else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    if locked(&state.mcp.sessions).remove(id).is_none() {
        return session_error(&Value::Null, StatusCode::NOT_FOUND, UNKNOWN_SESSION, None);
    }
    state.mcp.pending.end_session(id);
    StatusCode::NO_CONTENT.into_response()
}

const UNKNOWN_SESSION: &str = "Unknown or expired MCP-Session-Id; send initialize without an MCP-Session-Id header to start a new session";
const SESSION_REQUIRED: &str =
    "MCP-Session-Id header is required; send initialize to start a session";

/// The challenge tells a client where to sign in. Launched agents (`offer_oauth` off) cannot open
/// a browser for that, and it would mint them a credential that outlives their session.
fn unauthorized(headers: &HeaderMap, presented: bool, offer_oauth: bool) -> Response {
    let mut challenge = Vec::new();
    if offer_oauth {
        challenge.push(format!(
            "resource_metadata=\"{}/.well-known/oauth-protected-resource/mcp\"",
            crate::mcp_oauth::request_origin(headers)
        ));
    }
    if presented {
        challenge.push("error=\"invalid_token\"".to_owned());
    }
    let challenge = format!("Bearer {}", challenge.join(", "));
    (
        StatusCode::UNAUTHORIZED,
        [
            (header::CACHE_CONTROL, "no-store"),
            (header::WWW_AUTHENTICATE, challenge.trim_end()),
        ],
        axum::Json(json!({
            "error": "invalid_mcp_credential",
            "message": "A valid T3 Code MCP credential is required.",
        })),
    )
        .into_response()
}

fn bearer_token(headers: &HeaderMap) -> Option<String> {
    read_header(headers, "authorization")
        .and_then(|value| {
            let (scheme, token) = value.trim().split_once(' ')?;
            scheme
                .eq_ignore_ascii_case("bearer")
                .then(|| token.trim().to_owned())
        })
        .filter(|token| !token.is_empty())
}

/// A thread credential, or an outside client's session; app sessions never reach `/mcp`.
async fn authenticate(state: &SharedState, headers: &HeaderMap) -> Result<Caller, Response> {
    let Some(token) = bearer_token(headers) else {
        return Err(unauthorized(headers, false, true));
    };
    if let Some(credential) = state.auth.thread_credentials.resolve(&token) {
        return Ok(Caller::thread(credential));
    }
    if registry::looks_like_token(&token) {
        let inner = state.clone();
        let staged = token.clone();
        if let Ok(Some(credential)) = state
            .write(move |connection| inner.auth.thread_credentials.adopt(connection, &staged))
            .await
        {
            return Ok(Caller::thread(credential));
        }
        return Err(unauthorized(headers, true, false));
    }
    match authenticate_client(state, headers).await {
        Ok(client) => Ok(Caller::client(client)),
        // A signed token names an outside client's session; anything else came from an agent.
        Err(_) => Err(unauthorized(headers, true, token.contains('.'))),
    }
}

/// Why a request is no MCP client's: its credential, or this server could not check it.
#[derive(Debug)]
pub enum ClientRefusal {
    Credential,
    Unavailable,
}

/// `authenticateMcpClient`: an outside client's own session, an approved agent's or another
/// environment's peer link. A link's use moves its end out ([`Auth::renew_peer_link`]).
///
/// [`Auth::renew_peer_link`]: crate::auth::Auth::renew_peer_link
pub async fn authenticate_client(
    state: &SharedState,
    headers: &HeaderMap,
) -> Result<ClientCaller, ClientRefusal> {
    let Some(token) = bearer_token(headers) else {
        return Err(ClientRefusal::Credential);
    };
    let claims = state.auth.token_claims(&token).unwrap_or(Value::Null);
    let inner = state.clone();
    let session = state
        .read(move |connection| Ok(inner.auth.verify_session_token(connection, &token)))
        .await
        .map_err(|_| ClientRefusal::Unavailable)?
        .map_err(|_| ClientRefusal::Credential)?;
    if session.subject != MCP_CLIENT_SUBJECT || session.method != SessionMethod::Bearer.as_str() {
        return Err(ClientRefusal::Credential);
    }
    let linked = claims["plk"] == 1;
    let link_expires_at = if linked {
        let (id, expires_at) = (session.session_id.clone(), session.expires_at_ms);
        let renewed = state
            .write(move |connection| {
                crate::auth::Auth::renew_peer_link(connection, &id, expires_at)
            })
            .await
            .map_err(|_| ClientRefusal::Unavailable)?;
        // A revoke can land between the verification and the update.
        Some(renewed.ok_or(ClientRefusal::Credential)?)
    } else {
        None
    };
    let label = state
        .read({
            let id = session.session_id.clone();
            move |connection| {
                connection.query_row(
                    "SELECT client_label FROM auth_sessions WHERE session_id = ?1",
                    [id],
                    |row| row.get::<_, Option<String>>(0),
                )
            }
        })
        .await
        .ok()
        .flatten();
    let access = if session.has_scope("orchestration:operate") {
        claims["rtc"].as_str().unwrap_or("approval-required")
    } else {
        "read-only"
    };
    Ok(ClientCaller {
        access: access.to_owned(),
        session_id: session.session_id,
        label: label.unwrap_or_else(|| "MCP client".into()),
        linked,
        hosted_app_url: (!linked).then(hosted_app_origin),
        link_expires_at,
        narrowed_to: None,
        sender_thread: None,
    })
}

fn no_store_json(status: StatusCode, error: &str, message: &str) -> Response {
    (
        status,
        [(header::CACHE_CONTROL, "no-store")],
        axum::Json(json!({"error": error, "message": message})),
    )
        .into_response()
}

/// `authenticateRequest`: the caller with what this request's headers ask or say about it.
async fn admit(state: &SharedState, headers: &HeaderMap) -> Result<Caller, Response> {
    let mut caller = authenticate(state, headers).await?;
    let Some(client) = caller.client.as_mut() else {
        return Ok(caller);
    };
    if client.linked {
        if let Some(sender) = read_header(headers, SENDER_THREAD_HEADER).and_then(sender_thread) {
            client.sender_thread = Some(sender);
        }
        if let Some(label) = read_header(headers, LINK_LABEL_HEADER).and_then(link_label) {
            client.label = label;
        }
    }
    if let Some(limit) = read_header(headers, MODE_LIMIT_HEADER) {
        let Some(limit) = mode_limit(limit) else {
            return Err(no_store_json(
                StatusCode::BAD_REQUEST,
                "invalid_mode_limit",
                "T3-Mode-Limit must be <runtimeMode>/<interactionMode>, e.g. auto/default.",
            ));
        };
        client.narrowed_to = Some(limit);
    }
    if client.linked
        && let Some(disabled) = crate::host::managed_policy::links_disabled()
    {
        return Err(no_store_json(
            StatusCode::FORBIDDEN,
            "linked_environments_off",
            disabled,
        ));
    }
    Ok(caller)
}

/// Says on `response` when the calling link's session now ends.
pub fn with_link_expiry(mut response: Response, expires_at: Option<i64>) -> Response {
    if let Some(value) =
        expires_at.and_then(|at| HeaderValue::from_str(&crate::time::format_iso(at)).ok())
    {
        response.headers_mut().insert(LINK_EXPIRES_AT_HEADER, value);
    }
    response
}

fn mode_limit(header: &str) -> Option<(String, String)> {
    let (runtime, interaction) = header.trim().split_once('/')?;
    let known = matches!(
        runtime,
        "approval-required" | "auto-accept-edits" | "auto" | "full-access"
    ) && matches!(interaction, "default" | "plan");
    known.then(|| (runtime.to_owned(), interaction.to_owned()))
}

/// `<environmentId>/<threadId>/<title>`, each URI-encoded; a malformed one only loses the name.
fn sender_thread(header: &str) -> Option<Value> {
    let parts: Vec<&str> = header.trim().split('/').collect();
    let [environment_id, thread_id, title] = parts.as_slice() else {
        return None;
    };
    let environment_id = strict_decode_uri_component(environment_id)?;
    let thread_id = strict_decode_uri_component(thread_id)?;
    let title = strict_decode_uri_component(title)?;
    let (environment_id, thread_id) = (environment_id.trim(), thread_id.trim());
    (!environment_id.is_empty() && !thread_id.is_empty())
        .then(|| json!({"environmentId": environment_id, "threadId": thread_id, "title": title}))
}

/// A linked environment's current name, within the length a client name has at registration.
fn link_label(header: &str) -> Option<String> {
    let label: String = strict_decode_uri_component(header)?
        .trim()
        .chars()
        .take(100)
        .collect();
    (!label.is_empty()).then_some(label)
}

/// `decodeURIComponent`, `None` where it throws.
fn strict_decode_uri_component(text: &str) -> Option<String> {
    let mut out = Vec::with_capacity(text.len());
    let mut bytes = text.bytes();
    while let Some(byte) = bytes.next() {
        if byte == b'%' {
            let high = char::from(bytes.next()?).to_digit(16)?;
            let low = char::from(bytes.next()?).to_digit(16)?;
            out.push(u8::try_from(high * 16 + low).ok()?);
        } else {
            out.push(byte);
        }
    }
    String::from_utf8(out).ok()
}

/// The per-request flags (`makeMcpAuthMiddleware`): settings, the forge lookup, headers.
async fn with_request_flags(state: &SharedState, headers: &HeaderMap, caller: &mut Caller) {
    let settings = crate::server_config::read_settings(&state.config.settings_path());
    caller.flags.agent_feedback = settings
        .get("agentFeedback")
        .and_then(|feedback| feedback.get("mode"))
        .and_then(Value::as_str)
        .unwrap_or("off")
        .to_owned();
    caller.flags.workflows = settings.get("workflowsEnabled") == Some(&json!(true));
    caller.flags.thread_groups = settings.get("threadGroupsEnabled") == Some(&json!(true));
    caller.flags.linked_environments = crate::host::managed_policy::links_disabled().is_none();
    caller.exposure = read_header(headers, TOOL_EXPOSURE_HEADER)
        .map(str::trim)
        .filter(|mode| matches!(*mode, "deferred" | "deferred-proxy"))
        .map(str::to_owned);
    caller.direct_tools = read_header(headers, DIRECT_TOOLS_HEADER).map(str::trim) == Some("1");
    caller.origin = Some(crate::mcp_oauth::request_origin(headers));
    if let Some(thread) = &caller.thread {
        let id = thread.thread_id.clone();
        caller.flags.fenced = state
            .read(move |connection| {
                crate::orchestration::setup_script::started_by_fenced_link(connection, &id)
            })
            .await
            .unwrap_or(false);
        caller.flags.forge = forge_of_thread(state, &thread.thread_id).await;
    }
}

/// Whether the thread's project is on a forge T3 reads (`PullRequestService.servesProject`),
/// cached a minute per thread; unanswered within a second, the request goes on without it.
async fn forge_of_thread(state: &SharedState, thread_id: &str) -> Option<bool> {
    if let Some((at, serves)) = locked(&state.mcp.forge).get(thread_id).copied()
        && at.elapsed() < FORGE_CACHE_TTL
    {
        return Some(serves);
    }
    let lookup = {
        let state = state.clone();
        let thread_id = thread_id.to_owned();
        tokio::spawn(async move {
            let id = thread_id.clone();
            let project: Option<String> = state
                .read(move |connection| {
                    connection
                        .query_row(
                            "SELECT json_extract(payload_json, '$.projectId')
                             FROM orchestration_v2_projection_threads WHERE thread_id = ?1",
                            [id],
                            |row| row.get(0),
                        )
                        .or_else(|error| match error {
                            rusqlite::Error::QueryReturnedNoRows => Ok(None),
                            other => Err(other),
                        })
                })
                .await
                .ok()
                .flatten();
            let project = project?;
            let served = !crate::forge::pull_requests::workspace_projects(
                &state,
                Some(&project),
                None,
                None,
            )
            .await
            .supported
            .is_empty();
            locked(&state.mcp.forge).insert(thread_id, (Instant::now(), served));
            Some(served)
        })
    };
    tokio::time::timeout(FORGE_LOOKUP_WAIT, lookup)
        .await
        .ok()
        .and_then(Result::ok)
        .flatten()
}

/// The tools `caller` may call, in registration order.
fn tools_for(caller: &Caller) -> impl Iterator<Item = &'static catalog::CatalogTool> + '_ {
    catalog::CATALOG
        .iter()
        .filter(|tool| tool.enabled_when.admits(caller))
}

/// `layerDeferredListing`: what `tools/list` shows beyond what the caller may call.
fn listed(state: &SharedState, caller: &Caller, name: &str) -> bool {
    let provider_session = caller.thread.as_ref().map(|t| &t.provider_session_id);
    if provider_session.is_some() && caller.direct_tools && !CODEX_DIRECT_ONLY.contains(&name) {
        return false;
    }
    match (&caller.exposure, provider_session) {
        (Some(mode), Some(session)) => state.mcp.is_listed(session, name, mode),
        _ => name != "tool_search" && name != "tool_call",
    }
}

/// A JSON-RPC message as the TS server's MCP transport writes it: one JSON line.
fn rpc_message(message: &Value) -> Response {
    (
        [(header::CONTENT_TYPE, "application/json")],
        format!("{message}\n"),
    )
        .into_response()
}

fn rpc_result(id: &Value, result: Value) -> Response {
    rpc_message(&json!({"jsonrpc": "2.0", "id": id, "result": result}))
}

fn rpc_error(id: &Value, code: i64, message: impl Into<String>) -> Response {
    rpc_message(&json!({
        "jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message.into()},
    }))
}

fn session_error(id: &Value, status: StatusCode, message: &str, tag: Option<&str>) -> Response {
    let mut error = json!({"code": -32600, "message": message});
    if let Some(tag) = tag {
        error["_tag"] = json!(tag);
    }
    (
        status,
        axum::Json(json!({"jsonrpc": "2.0", "id": id, "error": error})),
    )
        .into_response()
}

/// An open session: the protocol its `initialize` settled and the client capabilities it gave.
struct OpenSession {
    protocol: &'static str,
    capabilities: Value,
}

/// `_meta` keys of the sessionless protocol.
const PROTOCOL_META: &str = "io.modelcontextprotocol/protocolVersion";
const CAPABILITIES_META: &str = "io.modelcontextprotocol/clientCapabilities";
const SERVER_INFO_META: &str = "io.modelcontextprotocol/serverInfo";
/// `HEADER_MISMATCH_ERROR_CODE` / `UNSUPPORTED_PROTOCOL_VERSION_ERROR_CODE`.
const HEADER_MISMATCH: i64 = -32020;
const UNSUPPORTED_PROTOCOL: i64 = -32022;

fn rejected(id: &Value, status: StatusCode, error: Value) -> Response {
    (
        status,
        axum::Json(json!({"jsonrpc": "2.0", "id": id, "error": error})),
    )
        .into_response()
}

fn with_protocol(mut response: Response, protocol: &str) -> Response {
    if let Ok(value) = HeaderValue::from_str(protocol) {
        response.headers_mut().insert("mcp-protocol-version", value);
    }
    response
}

/// `decodeRoutingHeader`: printable ASCII as is, or `=?base64?...?=` UTF-8.
fn decode_routing_header(value: &str) -> Option<String> {
    match value
        .strip_prefix("=?base64?")
        .and_then(|rest| rest.strip_suffix("?="))
    {
        Some(encoded) => base64::engine::general_purpose::STANDARD
            .decode(encoded)
            .ok()
            .and_then(|bytes| String::from_utf8(bytes).ok()),
        None => value
            .chars()
            .all(|c| c == '\t' || (' '..='~').contains(&c))
            .then(|| value.to_owned()),
    }
}

/// `selectHttpProtocol`'s checks for a sessionless request, in its order.
fn check_stateless(headers: &HeaderMap, message: &Value) -> Result<(), (StatusCode, Value)> {
    let mismatch = |message: &str| {
        Err((
            StatusCode::BAD_REQUEST,
            json!({"code": HEADER_MISMATCH, "message": message}),
        ))
    };
    let invalid = |message: &str| {
        Err((
            StatusCode::BAD_REQUEST,
            json!({"code": -32602, "message": message}),
        ))
    };
    let Some(version) = read_header(headers, "mcp-protocol-version") else {
        return mismatch("MCP-Protocol-Version header is required");
    };
    let method = message.get("method").and_then(Value::as_str);
    let cancellation = method == Some("notifications/cancelled") && message.get("id").is_none();
    let meta = message["params"]
        .get("_meta")
        .filter(|meta| meta.is_object());
    let claim = meta.and_then(|meta| meta.get(PROTOCOL_META));
    if !cancellation && !claim.is_some_and(Value::is_string) {
        return invalid("Required request metadata is missing");
    }
    if (!cancellation || claim.is_some()) && claim.and_then(Value::as_str) != Some(version) {
        return mismatch("MCP-Protocol-Version header does not match request metadata");
    }
    if !cancellation && !meta.is_some_and(|meta| meta[CAPABILITIES_META].is_object()) {
        return invalid(&format!("{CAPABILITIES_META} request metadata is required"));
    }
    if version != STATELESS_PROTOCOL {
        return Err((
            StatusCode::BAD_REQUEST,
            json!({
                "code": UNSUPPORTED_PROTOCOL,
                "message": format!("Unsupported protocol version '{version}'"),
                "data": {"supported": PROTOCOL_VERSIONS, "requested": version},
            }),
        ));
    }
    let Some(method) = method.filter(|method| read_header(headers, "mcp-method") == Some(*method))
    else {
        return mismatch("Mcp-Method header does not match request method");
    };
    if method == "tools/call" || method == "prompts/get" {
        let name = message["params"]["name"].as_str();
        let header = read_header(headers, "mcp-name").and_then(decode_routing_header);
        if name.is_none() || header.as_deref() != name {
            return mismatch("Mcp-Name header does not match request parameters");
        }
    }
    Ok(())
}

async fn handle(State(state): State<SharedState>, headers: HeaderMap, body: String) -> Response {
    // The transport admits no browser origin; refuse it before credentials, as the spec asks.
    if headers.contains_key(header::ORIGIN) {
        return StatusCode::FORBIDDEN.into_response();
    }
    let caller = match admit(&state, &headers).await {
        Ok(caller) => caller,
        Err(response) => return response,
    };
    let expires_at = caller.link_expires_at();
    with_link_expiry(respond(state, headers, body, caller).await, expires_at)
}

/// Answers an admitted caller's message.
async fn respond(
    state: SharedState,
    headers: HeaderMap,
    body: String,
    mut caller: Caller,
) -> Response {
    let Ok(message) = serde_json::from_str::<Value>(&body) else {
        return rpc_error(&Value::Null, -32700, "Parse error");
    };
    let id = message.get("id").cloned();
    let reply_id = id
        .clone()
        .filter(|id| id.is_string() || id.is_number())
        .unwrap_or(Value::Null);
    let method = message.get("method").and_then(Value::as_str);
    let params = message.get("params").cloned().unwrap_or(Value::Null);
    let protocol_header = read_header(&headers, "mcp-protocol-version");
    let claimed = params
        .get("_meta")
        .is_some_and(|meta| meta.get(PROTOCOL_META).is_some());
    let is_initialize = method == Some("initialize") && reply_id != Value::Null;
    let stateless = claimed || (!is_initialize && protocol_header == Some(STATELESS_PROTOCOL));
    let is_response = method.is_none()
        && id
            .as_ref()
            .is_some_and(|id| !id.is_object() && !id.is_array() && !id.is_boolean())
        && message.get("result").is_some() != message.get("error").is_some();

    if stateless {
        if let Err((status, error)) = check_stateless(&headers, &message) {
            return rejected(&reply_id, status, error);
        }
        let (Some(method), Some(id)) = (method, id) else {
            // Notifications (and stray replies) need no answer here.
            return StatusCode::ACCEPTED.into_response();
        };
        if method != "tools/list" && method != "tools/call" {
            return rejected(
                &reply_id,
                StatusCode::NOT_FOUND,
                json!({"code": -32601, "message": format!("Method not found: {method}"), "_tag": "MethodNotFound"}),
            );
        }
        with_request_flags(&state, &headers, &mut caller).await;
        let meta = &params["_meta"];
        let input = std::sync::Arc::new(client_input::ClientInput {
            capabilities: meta[CAPABILITIES_META].clone(),
            responses: params["inputResponses"].as_object().cloned(),
            request_state: params["requestState"].as_str().map(str::to_owned),
            ..Default::default()
        });
        caller.input = client_input::InputSlot(Some(input), None);
        let server_info = json!({"name": "T3 Code", "version": SERVER_INFO_VERSION});
        let result = match answer_request(&state, &caller, method, &params).await {
            Ok(result) => result,
            Err((code, message)) => return rpc_error(&id, code, message),
        };
        if let Some(request) = caller.input.take_request() {
            let mut answer = serde_json::Map::new();
            answer.insert("_meta".into(), json!({SERVER_INFO_META: server_info}));
            answer.insert("resultType".into(), json!("input_required"));
            if let Value::Object(request) = request {
                answer.extend(request);
            }
            return rpc_result(&id, Value::Object(answer));
        }
        let mut answer = serde_json::Map::new();
        let mut meta = serde_json::Map::new();
        meta.insert(SERVER_INFO_META.into(), server_info);
        let Value::Object(result) = result else {
            return rpc_result(&id, result);
        };
        if let Some(Value::Object(own)) = result.get("_meta") {
            meta.extend(own.clone());
        }
        answer.insert("_meta".into(), Value::Object(meta));
        answer.insert("resultType".into(), json!("complete"));
        if method == "tools/list" {
            answer.insert("ttlMs".into(), json!(0));
            answer.insert("cacheScope".into(), json!("private"));
        }
        answer.extend(result.into_iter().filter(|(key, _)| key != "_meta"));
        return rpc_result(&id, Value::Object(answer));
    }

    let session = read_header(&headers, "mcp-session-id").map(str::trim);
    let open = session.and_then(|session| {
        locked(&state.mcp.sessions)
            .get(session)
            .map(|open| (open.protocol, open.capabilities.clone()))
    });
    if session.is_some() && open.is_none() {
        return session_error(&reply_id, StatusCode::NOT_FOUND, UNKNOWN_SESSION, None);
    }
    if method.is_none() && !is_response {
        return rpc_error(&Value::Null, -32600, "Invalid Request");
    }
    if is_initialize {
        if session.is_some() {
            return session_error(
                &reply_id,
                StatusCode::BAD_REQUEST,
                "initialize must not include an MCP-Session-Id header",
                Some("InvalidRequest"),
            );
        }
        let asked = params.get("protocolVersion").and_then(Value::as_str);
        let version = PROTOCOL_VERSIONS
            .into_iter()
            .find(|v| asked == Some(*v))
            .unwrap_or(PROTOCOL_VERSIONS[0]);
        let mut response = rpc_result(
            &reply_id,
            json!({
                "protocolVersion": version,
                "capabilities": {"logging": {}, "tools": {"listChanged": true}, "completions": {}},
                "serverInfo": {"name": "T3 Code", "version": SERVER_INFO_VERSION},
            }),
        );
        let session = uuid::Uuid::new_v4().to_string();
        locked(&state.mcp.sessions).insert(
            session.clone(),
            OpenSession {
                protocol: version,
                capabilities: params.get("capabilities").cloned().unwrap_or(Value::Null),
            },
        );
        if let Ok(value) = HeaderValue::from_str(&session) {
            response.headers_mut().insert("mcp-session-id", value);
        }
        return with_protocol(response, version);
    }
    let (Some(session), Some((protocol, capabilities))) = (session, open) else {
        return session_error(
            &reply_id,
            StatusCode::BAD_REQUEST,
            SESSION_REQUIRED,
            Some("InvalidRequest"),
        );
    };
    let accepted = || {
        (
            StatusCode::ACCEPTED,
            [(header::CONTENT_TYPE, "application/json")],
        )
            .into_response()
    };
    if is_response {
        // The client's reply to an `elicitation/create` this server sent mid-call.
        if let Some(id) = &id {
            state.mcp.pending.answer(session, id, message.clone());
        }
        return accepted();
    }
    let (Some(method), Some(id)) = (method, id) else {
        return with_protocol(accepted(), protocol);
    };
    with_request_flags(&state, &headers, &mut caller).await;
    if method == "tools/call" {
        return session_call(state, caller, session, protocol, capabilities, id, params).await;
    }
    let response = match answer_request(&state, &caller, method, &params).await {
        Ok(result) => rpc_result(&id, result),
        Err((code, message)) => rpc_error(&id, code, message),
    };
    with_protocol(response, protocol)
}

/// A request's result, or its JSON-RPC error code and message.
async fn answer_request(
    state: &SharedState,
    caller: &Caller,
    method: &str,
    params: &Value,
) -> Result<Value, (i64, String)> {
    match method {
        "ping" => Ok(json!({})),
        "resources/list" => Ok(json!({"resources": []})),
        "resources/templates/list" => Ok(json!({"resourceTemplates": []})),
        "prompts/list" => Ok(json!({"prompts": []})),
        "tools/list" => {
            let tools: Vec<Value> = tools_for(caller)
                .filter(|tool| listed(state, caller, &tool.name))
                .map(|tool| tool.tool.clone())
                .collect();
            Ok(json!({"tools": tools}))
        }
        "tools/call" => {
            let Some(name) = params.get("name").and_then(Value::as_str) else {
                return Err((-32602, "Invalid method parameters".into()));
            };
            let args = match params.get("arguments") {
                None | Some(Value::Null) => json!({}),
                Some(args @ Value::Object(_)) => args.clone(),
                Some(_) => return Err((-32602, "Invalid method parameters".into())),
            };
            match call_tool(state, caller, name, args).await {
                Ok(result) => Ok(result),
                Err(message)
                    if caller.input.is_stateless()
                        && tools_for(caller).any(|tool| tool.name == name) =>
                {
                    let kind = if caller.input.is_continuation() {
                        "internal"
                    } else {
                        "invalidInput"
                    };
                    Ok(json!({
                        "_meta": {TOOL_ERROR_META: {"kind": kind}},
                        "content": [{"type": "text", "text": message}],
                        "isError": true,
                    }))
                }
                Err(message) => Err((-32602, message)),
            }
        }
        _ => Err((-32601, format!("Method not found: {method}"))),
    }
}

/// Aborts a call's task once nothing waits for its answer (the client went away).
struct CallTask(tokio::task::JoinHandle<Value>);

impl Drop for CallTask {
    fn drop(&mut self) {
        self.0.abort();
    }
}

fn sse_event(message: &Value) -> Result<String, std::convert::Infallible> {
    Ok(format!("data: {message}\n\n"))
}

/// A session's `tools/call`: a JSON answer, unless the tool asks the client something first; then
/// the answer is an event stream carrying those requests and, last, the call's result.
async fn session_call(
    state: SharedState,
    mut caller: Caller,
    session: &str,
    protocol: &'static str,
    capabilities: Value,
    id: Value,
    params: Value,
) -> Response {
    let (outgoing, mut requests) = tokio::sync::mpsc::unbounded_channel();
    caller.input = client_input::InputSlot(
        Some(std::sync::Arc::new(client_input::ClientInput {
            capabilities,
            session: Some(client_input::SessionAsker {
                outgoing,
                pending: state.mcp.pending.clone(),
            }),
            ..Default::default()
        })),
        Some(session.to_owned()),
    );
    let mut task = CallTask(tokio::spawn(async move {
        let answer = answer_request(&state, &caller, "tools/call", &params).await;
        match answer {
            Ok(result) => json!({"jsonrpc": "2.0", "id": id, "result": result}),
            Err((code, message)) => {
                json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message}})
            }
        }
    }));
    let first = tokio::select! {
        biased;
        done = &mut task.0 => {
            let message = done.unwrap_or_else(|_| json!({
                "jsonrpc": "2.0", "id": Value::Null,
                "error": {"code": -32603, "message": "Internal error"},
            }));
            return with_protocol(rpc_message(&message), protocol);
        }
        Some(first) = requests.recv() => first,
    };
    let events = futures_util::stream::unfold(
        (Some(first), requests, task, false),
        |(first, mut requests, mut task, finished)| async move {
            if let Some(first) = first {
                return Some((sse_event(&first), (None, requests, task, false)));
            }
            if finished {
                return None;
            }
            tokio::select! {
                biased;
                Some(request) = requests.recv() => {
                    Some((sse_event(&request), (None, requests, task, false)))
                }
                done = &mut task.0 => {
                    let message = done.ok()?;
                    Some((sse_event(&message), (None, requests, task, true)))
                }
            }
        },
    );
    with_protocol(
        (
            [(header::CONTENT_TYPE, "text/event-stream")],
            axum::body::Body::from_stream(events),
        )
            .into_response(),
        protocol,
    )
}

/// Tools declared with the default `failureMode: "error"`: Effect's `McpServer` sends their
/// failure's `Error.message`. Every other toolkit returns failures (`failureMode: "return"`), which
/// it always sends JSON-encoded.
fn reports_error_message(name: &str) -> bool {
    name.starts_with("device_")
        || name.starts_with("preview_")
        || name.starts_with("pull_request_")
        || name.starts_with("ci_")
        || matches!(
            name,
            "list_issues"
                | "read_issue"
                | "create_issue"
                | "comment_on_issue"
                | "set_issue_state"
                | "link_issue"
                | "unlink_issue"
                | "list_thread_issues"
                | "link_pull_request"
                | "link_pull_requests"
                | "unlink_pull_request"
                | "unlink_pull_requests"
                | "list_thread_pull_requests"
                | "watch_pull_request"
                | "unwatch_pull_request"
                | "write_pull_request_guides"
                | "read_pull_request_guide"
        )
}

/// `registerImageTool`'s operation for the tools it registers outside their toolkit.
fn image_tool_operation(name: &str) -> Option<&'static str> {
    match name {
        "device_screenshot" => Some("screenshot"),
        "html_preview" => Some("preview"),
        "preview_snapshot" => Some("snapshot"),
        _ => None,
    }
}

/// A tool's result as Effect's `McpServer` shapes its `CallToolResult`.
pub fn tool_result(name: &str, result: ToolResult) -> Value {
    if let (Err(failure), Some(operation)) = (&result, image_tool_operation(name)) {
        return image_tool_failure(name, operation, failure);
    }
    match result {
        Ok(ToolOutput::Json(value)) => json!({
            "content": [{"type": "text", "text": value.to_string()}],
            "structuredContent": value,
            "isError": false,
        }),
        Ok(ToolOutput::Image { metadata, png }) => json!({
            "content": [
                {"type": "text", "text": metadata.to_string()},
                {
                    "type": "image",
                    "data": base64::engine::general_purpose::STANDARD.encode(png),
                    "mimeType": "image/png",
                },
            ],
            "structuredContent": metadata,
            "isError": false,
        }),
        Ok(ToolOutput::Blocks {
            content,
            structured,
        }) => json!({
            "content": content,
            "structuredContent": structured,
            "isError": false,
        }),
        Err(failure) => {
            let mut info = json!({"kind": "failure"});
            if let Some(tag) = failure.get("_tag").and_then(Value::as_str) {
                info["tag"] = json!(tag);
            }
            let text = reports_error_message(name)
                .then(|| failure_message(&failure))
                .flatten()
                .unwrap_or_else(|| failure.to_string());
            json!({
                "_meta": {TOOL_ERROR_META: info},
                "content": [{"type": "text", "text": text}],
                "isError": true,
            })
        }
    }
}

/// `imageToolFailure`: the failure's tag, operation and message in `structuredContent.error`,
/// the message as text.
fn image_tool_failure(name: &str, operation: &str, failure: &Value) -> Value {
    let tag = failure["_tag"]
        .as_str()
        .map_or_else(|| format!("{name}Error"), str::to_owned);
    let message = failure_message(failure).unwrap_or_default();
    let text = match name {
        "device_screenshot"
            if tag == "DeviceOperationError" && failure["reason"] == "hub_rejected" =>
        {
            format!(
                "{message} Call device_list to check the device state, and device_open if it needs to be reopened."
            )
        }
        "device_screenshot" if !tag.starts_with("Device") && tag != "OrchestratorMcpFailure" => {
            "Device screenshot failed.".to_owned()
        }
        "html_preview" if tag != "OrchestratorMcpFailure" && tag != "AiError" => {
            "HTML preview failed.".to_owned()
        }
        "preview_snapshot" => format!("Preview snapshot failed: {message}"),
        _ => message.clone(),
    };
    json!({
        "content": [{"type": "text", "text": text}],
        "structuredContent": {"error": {
            "_tag": tag,
            "operation": operation,
            "failureCount": 1,
            "message": if name == "preview_snapshot" { &message } else { &text },
        }},
        "isError": true,
    })
}

/// The `Error.message` of a declared failure, which Effect 4.2's `McpServer` sends instead of the
/// encoded error when it is not empty: a `message` field, or the class's own `message` getter.
fn failure_message(failure: &Value) -> Option<String> {
    let field = |key: &str| failure[key].as_str().unwrap_or_default();
    let message = match failure["_tag"].as_str()? {
        "McpCapabilityUnavailableError" => format!(
            "MCP credential does not grant the {} capability.",
            field("capability")
        ),
        "PreviewAutomationUnavailableError" => "MCP credential does not grant the preview capability: browser preview tools are off for this thread. Do not retry them. To check a page, use a headless browser from the shell, such as Playwright, or curl. The user can turn on \"Agent browser access\" in Settings; it applies when the agent session next starts.".into(),
        "IssueOperationError" => format!(
            "Issue operation {} failed: {}",
            field("operation"),
            field("detail")
        ),
        "IssueUnavailableError" => match field("reason") {
            "tool-missing" => "The tool this tracker is read through is not installed or set up.",
            "unauthenticated" => "This tracker has no working credentials.",
            _ => "Issues cannot be browsed for this project yet.",
        }
        .to_owned(),
        "IssueTargetIncompleteError" => {
            "Pass either url, or key (with projectId when not running inside a T3 thread).".into()
        }
        "IssueProjectRequiredError" => {
            "Pass projectId: this MCP client is not running inside a T3 thread.".into()
        }
        "IssueThreadRequiredError" | "PullRequestThreadRequiredError" => {
            "Pass threadId: this MCP client is not running inside a T3 thread.".into()
        }
        "IssueThreadNotFoundError" => format!("Thread {} was not found.", field("threadId")),
        "IssueProjectNotFoundError" => format!(
            "Project {} was not found or has no issue tracker.",
            field("projectId")
        ),
        "IssueLinkFailedError" => "Could not change the issue link.".into(),
        "PullRequestLinkFailedError" => "Could not link the pull request.".into(),
        "PullRequestWatchFailedError" => {
            "Could not change whether the pull request is watched.".into()
        }
        "PullRequestWatchFromSubagentError" => "This thread is a subagent, so it cannot watch pull requests. Its parent thread owns the pull request: finish your task and report back instead.".into(),
        "PullRequestUnlinkFailedError" => "Could not unlink the pull request.".into(),
        "PullRequestListFailedError" => "Could not list the pull request.".into(),
        "PullRequestProjectNotFoundError" => format!(
            "No project in this environment is a checkout of {}, so its pull requests cannot be read here. Add one with t3_project_create.",
            field("repository")
        ),
        "PullRequestGuideFailedError" | "PullRequestNothingToDoError" => field("detail").into(),
        "PullRequestForgeError" => failure["detail"]
            .as_str()
            .unwrap_or("Could not read this thread's project.")
            .into(),
        "PullRequestBranchHasNoneError" => {
            "This thread's branch has no known PR. Pass number, or open one with pull_request_create."
                .into()
        }
        "DeviceToolUnavailableError" => field("reason").into(),
        "DeviceHostUnavailableError" => format!(
            "{} is unavailable: {}",
            failure["hostLabel"]
                .as_str()
                .map_or_else(|| format!("Device host {}", field("hostId")), str::to_owned),
            field("reason")
        ),
        "DevicePlatformUnavailableError" => format!(
            "{} devices are unavailable on host {}: {}",
            field("platform"),
            field("hostId"),
            field("reason")
        ),
        "DeviceNotFoundError" => format!(
            "Device {} was not found on host {}.",
            field("deviceId"),
            field("hostId")
        ),
        "DeviceBootError" => {
            let explanation = match field("reason") {
                "disk_space" => "There is not enough free disk space on its device host.",
                "timeout" => "The device did not become ready in time.",
                _ => "The simulator or emulator could not start.",
            };
            let summary = format!("Device {} failed to boot: {explanation}", field("deviceId"));
            match failure["diagnostics"].as_str().filter(|d| !d.is_empty()) {
                Some(diagnostics) => format!("{summary}\n\n{diagnostics}"),
                None => format!(
                    "{summary} The device host sent no details. Try again or open another device; if it keeps failing, check the device on that host."
                ),
            }
        }
        "DeviceOperationError" => {
            let explanation = match field("reason") {
                "command_failed" => format!(
                    "The device command failed{}.",
                    failure["exitCode"]
                        .as_f64()
                        .map_or_else(String::new, |code| format!(" (exit code {code})"))
                ),
                "request_failed" => {
                    "Could not communicate with device support. Try refreshing devices.".into()
                }
                "invalid_payload" => "The device request could not be encoded.".into(),
                "settings_failed" => "Could not read or save device settings.".into(),
                "hub_rejected" => "The device hub could not complete the request.".into(),
                _ => "Device support needs npm, which is not on the T3 server's PATH. Install npm (it comes with Node.js from nodejs.org), restart T3 Code, then retry.".into(),
            };
            format!("Device {} failed: {explanation}", field("operation"))
        }
        "DeviceActionUnavailableError" => {
            if field("reason") == "helper_missing" {
                format!(
                    "Device {} requires a helper missing from this install. Set up device support again.",
                    field("operation")
                )
            } else {
                format!(
                    "Device {} is not supported on {}.",
                    field("operation"),
                    field("platform")
                )
            }
        }
        "PullRequestUrlInvalidError" => "This is not a recognised pull request URL. For other HTTP(S) URLs, also pass repository and number.".into(),
        "PullRequestTargetIncompleteError" => "Pass either url, or both repository and number.".into(),
        "PullRequestHostRequiredError" => "This thread's project has no recognised remote. Pass host or url.".into(),
        "PullRequestUrlUnavailableError" => "This thread's project is on a host with no known pull request URL shape. Pass url.".into(),
        "PullRequestRepositoryInvalidError" => "Pass repository as owner/repo, without the host.".into(),
        "PullRequestCursorInvalidError" => {
            "This cursor is not from this tool. Pass a nextCursor from its last result.".into()
        }
        _ => field("message").into(),
    };
    (!message.is_empty()).then_some(message)
}

/// Runs a tool the caller may call; `Err` is the `InvalidParams` message.
pub(crate) fn call_tool<'a>(
    state: &'a SharedState,
    caller: &'a Caller,
    name: &'a str,
    args: Value,
) -> BoxFuture<'a, Result<Value, String>> {
    Box::pin(run_tool(state, caller, name, args))
}

async fn run_tool(
    state: &SharedState,
    caller: &Caller,
    name: &str,
    args: Value,
) -> Result<Value, String> {
    let Some(tool) = tools_for(caller).find(|tool| tool.name == name) else {
        return Err(format!("Tool '{name}' not found"));
    };
    if name == "tool_call" {
        return proxy_call(state, caller, args).await;
    }
    let mut fields = args.as_object().cloned().unwrap_or_default();
    // `schedule_task`'s schedule decodes from JSON text too (`OrchestratorMcpScheduleFromJsonString`).
    if name == "schedule_task"
        && let Some(Value::String(text)) = fields.get("schedule")
        && let Ok(schedule @ Value::Object(_)) = serde_json::from_str::<Value>(text)
    {
        fields.insert("schedule".into(), schedule);
    }
    // `delegate_task` decodes a target sent as JSON text too (`Schema.fromJsonString`).
    if name == "delegate_task"
        && let Some(Value::String(text)) = fields.get("target")
        && let Ok(target @ Value::Object(_)) = serde_json::from_str::<Value>(text)
    {
        fields.insert("target".into(), target);
    }
    // `modelSelection` advertises its options as an object but decodes as `ModelSelection`,
    // which takes the canonical array too.
    let mut advertised_fields = fields.clone();
    if let Some(options) = advertised_fields
        .get_mut("modelSelection")
        .and_then(|selection| selection.get_mut("options"))
        .filter(|options| options.is_array())
    {
        *options = Value::Object(serde_json::Map::new());
    }
    let checked = schema::check_with(
        &tool.tool["inputSchema"],
        &advertised_fields,
        string_rules::for_tool(name),
    )
    .and_then(|()| refine(name, &fields))
    .map_err(|message| format!("Invalid parameters for tool '{name}': {message}"));
    // An image tool answers its own failures, whatever they are.
    if let (Err(message), Some(operation)) = (&checked, image_tool_operation(name)) {
        // Only this one sends the whole error, which starts with where it arose.
        let message = if name == "html_preview" {
            format!("Toolkit.{name}.handle: {message}")
        } else {
            message.clone()
        };
        let failure = json!({"_tag": "AiError", "message": message});
        return Ok(image_tool_failure(name, operation, &failure));
    }
    checked?;
    // Optional arguments sent as null are absent (`McpClientInput`'s decoding).
    let mut fields: serde_json::Map<String, Value> =
        fields.into_iter().filter(|(_, v)| !v.is_null()).collect();
    if let Some(options) = fields
        .get_mut("modelSelection")
        .and_then(|selection| selection.get_mut("options"))
    {
        legacy_options_to_array(options);
    }
    string_rules::trim(name, &mut fields);
    for (tool, key, maximum) in CLAMPED_ARGUMENTS {
        if tool == name
            && let Some(value) = fields.get_mut(key)
            && value.as_f64().is_some_and(|n| n > maximum as f64)
        {
            *value = json!(maximum);
        }
    }
    if let Some(target) = linked_environment(state, name, &mut fields) {
        let result = tools::forwarded::call(state, caller, name, &target, fields).await;
        if !caller.input.has_request() {
            note_failure(caller, name, &result);
        }
        return Ok(tool_result(name, result));
    }
    let args = Value::Object(fields);
    for toolkit in TOOLKITS.iter().filter(|toolkit| (toolkit.enabled)(caller)) {
        if let Some(result) = (toolkit.call)(state, caller, name, args.clone()).await {
            if !caller.input.has_request() {
                note_failure(caller, name, &result);
            }
            return Ok(tool_result(name, result));
        }
    }
    Ok(tool_result(
        name,
        Err(tools::failure(
            "orchestration_error",
            &format!("{name} is not available on this server yet."),
        )),
    ))
}

/// `ToolFailures.note`: a thread's failed call, for a feedback report about that tool.
fn note_failure(caller: &Caller, name: &str, result: &ToolResult) {
    let (Some(thread), Err(failure)) = (&caller.thread, result) else {
        return;
    };
    let code = failure.get("code").and_then(Value::as_str);
    let closed = code.filter(|code| {
        let mut chars = code.chars();
        chars.next().is_some_and(|c| c.is_ascii_alphabetic())
            && code.len() <= 64
            && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
    });
    let code = closed.unwrap_or("unknown");
    if code != "cancelled" {
        crate::feedback::note_failure(&thread.thread_id, name, code);
    }
}

/// `clampedPositiveInt` arguments: a larger value decodes as the maximum.
const CLAMPED_ARGUMENTS: [(&str, &str, u32); 7] = [
    ("t3_preview_list", "limit", 50),
    ("t3_project_list", "limit", 100),
    ("t3_queue", "limit", 100),
    ("t3_thread_list", "limit", 100),
    ("t3_thread_read", "limit", 100),
    ("t3_thread_read", "runLimit", 50),
    ("t3_thread_read", "maxCharsPerItem", 20_000),
];

/// `coerceLegacyOptionsObjectToArray`: `{id: value}` options as selections, trimmed strings and
/// booleans only.
pub(crate) fn legacy_options_to_array(options: &mut Value) {
    let Value::Object(record) = options else {
        return;
    };
    let selections = record
        .iter()
        .filter_map(|(key, value)| {
            let id = key.trim();
            let value = match value {
                Value::String(text) if !text.trim().is_empty() => json!(text.trim()),
                Value::Bool(flag) => json!(flag),
                _ => return None,
            };
            (!id.is_empty()).then(|| json!({"id": id, "value": value}))
        })
        .collect();
    *options = Value::Array(selections);
}

/// Tools whose `environmentId` names an environment for their own reasons, not where to run.
const OWN_ENVIRONMENT_ARGUMENT: [&str; 3] = [
    "t3_environment_link",
    "t3_environment_unlink",
    "t3_thread_handoff",
];

/// `McpToolAccess.routed`: the linked environment a call names. One naming this environment runs
/// here, without the target.
fn linked_environment(
    state: &SharedState,
    name: &str,
    fields: &mut serde_json::Map<String, Value>,
) -> Option<String> {
    if OWN_ENVIRONMENT_ARGUMENT.contains(&name) {
        return None;
    }
    let target = fields.get("environmentId")?.as_str()?.to_owned();
    fields.remove("environmentId");
    (target != state.environment_id).then_some(target)
}

/// The checks the TS input schemas add beyond JSON Schema (`Schema.makeFilter`), for the tools
/// this server runs.
fn refine(name: &str, args: &serde_json::Map<String, Value>) -> Result<(), String> {
    tools::preview::refine(name, args)?;
    let given = |key: &str| args.get(key).is_some_and(|value| !value.is_null());
    if name == "t3_thread_update"
        && (args.get("action") == Some(&json!("rename"))) != given("title")
    {
        return Err("rename requires title; regenerate_title does not accept one.".into());
    }
    // `OrchestrationSearchThreadsInput.query`: a trimmed string of 2 to 200 characters.
    if name == "t3_thread_search"
        && let Some(query) = args.get("query").and_then(Value::as_str)
    {
        let trimmed =
            crate::orchestration::search::js::trim(&crate::orchestration::search::js::u16s(query))
                .len();
        if trimmed < 2 {
            return Err("Expected a value with a length of at least 2\n  at [\"query\"]".into());
        }
        if trimmed > 200 {
            return Err("Expected a value with a length of at most 200\n  at [\"query\"]".into());
        }
    }
    // `SourceControlCloneRepositoryInput`'s trimmed strings, in schema order.
    if name == "t3_project_clone"
        && let Some(key) = ["repository", "remoteUrl", "destinationPath"]
            .into_iter()
            .find(|key| {
                args.get(*key)
                    .and_then(Value::as_str)
                    .is_some_and(|v| v.trim().is_empty())
            })
    {
        return Err(format!("Expected a non-blank string\n  at [\"{key}\"]"));
    }
    // `ProjectIconOverride` is a union by `kind`; the advertised schema flattens it.
    if name == "t3_project_update"
        && let Some(icon) = args.get("projectIcon").filter(|icon| icon.is_object())
    {
        let required: &[&str] = match icon["kind"].as_str() {
            Some("lucide") => &["name", "color"],
            Some("emoji") => &["emoji"],
            Some("monogram") => &["text", "color"],
            _ => &[],
        };
        let missing: Vec<String> = required
            .iter()
            .filter(|key| icon.get(**key).is_none_or(Value::is_null))
            .map(|key| format!("Missing key\n  at [\"projectIcon\"][\"{key}\"]"))
            .collect();
        if !missing.is_empty() {
            return Err(missing.join("\n"));
        }
    }
    if matches!(name, "t3_theme_read" | "t3_theme_set")
        && args
            .get("themeId")
            .and_then(Value::as_str)
            .is_some_and(|id| !tools::theme::is_theme_id(id))
    {
        return Err(format!(
            "Expected a string matching the RegExp {}\n  at [\"themeId\"]",
            tools::theme::THEME_ID_PATTERN
        ));
    }
    Ok(())
}

/// `tool_call` (`registerToolCall`): runs a T3 tool by name for ACP harnesses that freeze their
/// tool list. A call whose arguments do not fit comes back as an error result carrying the
/// tool's schema, so the agent can retry.
async fn proxy_call(state: &SharedState, caller: &Caller, args: Value) -> Result<Value, String> {
    if caller.thread.is_none() {
        return Err("tool_call requires an active T3 thread session.".into());
    }
    let name = args
        .get("name")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or_default()
        .to_owned();
    if name.is_empty() {
        return Err("name is required.".into());
    }
    if name == "tool_call" || name == "tool_search" {
        return Err(format!("Cannot invoke '{name}' via tool_call."));
    }
    let arguments = match args.get("arguments") {
        None => json!({}),
        Some(value @ Value::Object(_)) => value.clone(),
        Some(_) => return Err("arguments must be a JSON object.".into()),
    };
    match call_tool(state, caller, &name, arguments).await {
        Ok(result) => Ok(result),
        Err(message) => match tools_for(caller).find(|tool| tool.name == name) {
            Some(tool) => Ok(json!({
                "content": [{
                    "type": "text",
                    "text": format!("{message}\nExpected inputSchema: {}", tool.tool["inputSchema"]),
                }],
                "isError": true,
            })),
            None => Err(message),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn thread_caller(capabilities: &[&str], subagent: bool) -> Caller {
        Caller::thread(ThreadCredential {
            provider_session_id: "ps".into(),
            thread_id: "thread-1".into(),
            provider_instance_id: "codex".into(),
            capabilities: capabilities.iter().map(|c| (*c).to_owned()).collect(),
            subagent,
            issued_at_ms: 0,
        })
    }

    fn client_caller() -> Caller {
        Caller::client(ClientCaller {
            session_id: "s".into(),
            label: "MCP client".into(),
            access: "approval-required".into(),
            linked: false,
            hosted_app_url: None,
            link_expires_at: None,
            narrowed_to: None,
            sender_thread: None,
        })
    }

    fn names(caller: &Caller) -> Vec<&'static str> {
        tools_for(caller).map(|tool| tool.name.as_str()).collect()
    }

    #[test]
    fn outside_clients_never_see_thread_tools() {
        let client = client_caller();
        let names = names(&client);
        assert!(!names.contains(&"device_list"));
        assert!(!names.contains(&"delegate_task"));
        assert!(names.contains(&"t3_thread_force_stop"));
        assert_eq!(client.client.as_ref().unwrap().access, "approval-required");
        assert_eq!(client.thread_with("device"), None);
    }

    #[test]
    fn thread_credentials_see_device_tools_and_need_the_capability() {
        let agent = thread_caller(&["orchestration", "device"], false);
        let listed = names(&agent);
        assert!(listed.contains(&"device_list"));
        assert!(!listed.contains(&"t3_thread_force_stop"));
        assert!(!listed.contains(&"t3_background_wait"));
        assert_eq!(agent.thread_with("device"), Some("thread-1"));
        let without = thread_caller(&["orchestration"], false);
        assert_eq!(without.thread_with("device"), None);
        let waiting = thread_caller(&["orchestration", "background-wait"], true);
        let listed = names(&waiting);
        assert!(listed.contains(&"t3_background_wait"));
        assert!(!listed.contains(&"watch_pull_request"));
    }
}
