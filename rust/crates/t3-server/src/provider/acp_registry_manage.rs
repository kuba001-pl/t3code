//! ACP Registry session and provider management (`ws.acpRegistry.*`, `AcpRegistrySessions`,
//! `AcpRegistryProbe.list/delete/providers/logout`): a short-lived `t3-code-session-manager`
//! agent per request, gated by what the instance's last probe advertised.

use std::future::Future;
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use super::Providers;
use super::acp::{AcpClient, AcpError, Spawn};
use super::acp_import;
use super::acp_registry::operation_error;
use crate::agent_scope::Agent;
use crate::orchestration::{ids, str_field};
use crate::server_config::read_settings;

const MANAGEMENT_TIMEOUT: Duration = Duration::from_secs(60);
const SESSION_CURSOR_MAX_LENGTH: usize = 4_096;
const LEGACY_SESSION_CURSOR_MAX_LENGTH: usize = 1_024;

#[derive(Clone, Copy, PartialEq)]
enum Operation {
    List,
    Delete,
    ProvidersList,
    ProvidersSet,
    ProvidersDisable,
    Logout,
}

/// `acpRegistryProbeFailure` for a management request.
fn probe_failure(error: &AcpError) -> Value {
    let detail = error.to_string().to_lowercase();
    let auth_words = ["authenticat", "credential", "login", "log in", "log-in"];
    let authentication_failed = matches!(error, AcpError::Rpc { code: -32000, .. })
        || auth_words.iter().any(|word| detail.contains(word));
    if authentication_failed {
        operation_error(
            "authentication_failed",
            "The ACP agent could not complete authentication.",
        )
    } else {
        operation_error(
            "probe_failed",
            "The ACP agent could not create a test session.",
        )
    }
}

/// `managementFailure`, with the agent's error as its `cause` as Node serializes it.
fn management_failure(operation: Operation, error: &AcpError) -> Value {
    let mut failure = classify_management_failure(operation, error);
    if let AcpError::Rpc { message, .. } = error {
        failure["cause"] = json!({"message": message, "name": "AcpRequestError"});
    }
    failure
}

fn classify_management_failure(operation: Operation, error: &AcpError) -> Value {
    if matches!(error, AcpError::Rpc { code: -32601, .. }) {
        return match operation {
            Operation::List => operation_error(
                "session_list_unsupported",
                "The ACP agent does not advertise session listing.",
            ),
            Operation::Delete => operation_error(
                "session_delete_unsupported",
                "The ACP agent does not advertise session deletion.",
            ),
            Operation::ProvidersList | Operation::ProvidersSet | Operation::ProvidersDisable => {
                operation_error(
                    "providers_unsupported",
                    "The ACP agent does not advertise provider configuration.",
                )
            }
            Operation::Logout => operation_error(
                "logout_unsupported",
                "The ACP agent does not advertise logout.",
            ),
        };
    }
    let classified = probe_failure(error);
    if classified["reason"] == "authentication_failed" {
        return classified;
    }
    match operation {
        Operation::Delete => {
            operation_error("session_delete_failed", "Could not delete the ACP session.")
        }
        Operation::ProvidersList => {
            operation_error("providers_list_failed", "Could not list ACP providers.")
        }
        Operation::ProvidersSet | Operation::ProvidersDisable => operation_error(
            "provider_configuration_failed",
            "Could not update the ACP provider configuration.",
        ),
        _ => classified,
    }
}

fn unsupported(method: &str) -> AcpError {
    AcpError::Rpc {
        code: -32601,
        message: format!("ACP agent does not advertise {method} support"),
        data: Value::Null,
    }
}

/// `initialize` for an agent no thread runs in.
pub(super) fn initialize_params() -> Value {
    super::acp_flavor::initialize_params(
        json!({
            "auth": {"terminal": false},
            "elicitation": {"url": {}},
            "fs": {"readTextFile": false, "writeTextFile": false},
            "terminal": false,
            "session": {"notices": {}, "compaction": {}},
        }),
        json!({"name": "t3-code-session-manager", "version": "0.0.0"}),
    )
}

/// `makeAcpRegistryManagementRuntime` + its `initialize`, then `run` against the agent.
async fn with_agent<F, Fut>(
    instance_id: &str,
    instance: &Value,
    cwd: &str,
    operation: Operation,
    timeout_message: (&str, &str),
    run: F,
) -> Result<Value, Value>
where
    F: FnOnce(Arc<AcpClient>, Value) -> Fut,
    Fut: Future<Output = Result<Value, AcpError>>,
{
    let flavor = super::acp_flavor::Flavor::for_instance("acpRegistry", instance_id, instance)
        .map_err(|message| operation_error("probe_failed", &message))?;
    let (client, _inbound) = AcpClient::spawn_with(&Spawn {
        command: &flavor.command,
        args: &flavor.args,
        cwd: std::path::Path::new(cwd),
        env: flavor.env.clone(),
        env_remove: Vec::new(),
        clean_env: false,
        watch: None,
        jsonrpc_member: true,
        log_label: "acp session manager",
        agent: Some(Agent::named("acp")),
    })
    .await
    .map_err(|error| management_failure(operation, &error))?;
    let work = async {
        let initialized = client.request("initialize", initialize_params()).await?;
        run(client.clone(), initialized).await
    };
    let result = tokio::time::timeout(MANAGEMENT_TIMEOUT, work).await;
    client.shutdown(Duration::from_secs(5)).await;
    match result {
        Ok(Ok(value)) => Ok(value),
        Ok(Err(error)) => Err(management_failure(operation, &error)),
        Err(_) => Err(operation_error(timeout_message.0, timeout_message.1)),
    }
}

/// `AcpRegistrySessions.project`.
pub(super) async fn project_root(providers: &Providers, project_id: &str) -> Result<String, Value> {
    let id = project_id.to_owned();
    let found = providers
        .engine()
        .read(move |connection| {
            use rusqlite::OptionalExtension;
            connection
                .query_row(
                    "SELECT workspace_root FROM projection_projects WHERE project_id = ?1 AND deleted_at IS NULL",
                    [&id],
                    |row| row.get::<_, String>(0),
                )
                .optional()
        })
        .await
        .map_err(|_| operation_error("project_not_found", &format!("Project {project_id} is unavailable.")))?;
    found.ok_or_else(|| {
        operation_error(
            "project_not_found",
            &format!("Project {project_id} was not found."),
        )
    })
}

/// `AcpRegistrySessions.sessionManager`: the instance, ready to launch, and its last snapshot.
pub(super) async fn session_manager(
    providers: &Providers,
    instance_id: &str,
) -> Result<(Value, Value), Value> {
    let config = &providers.engine().config;
    let settings = read_settings(&config.settings_path());
    let placeholders =
        crate::server_config::read_providers(std::path::Path::new("/nonexistent"), &settings);
    let Some(placeholder) = placeholders.iter().find(|p| p["instanceId"] == instance_id) else {
        return Err(operation_error(
            "instance_not_found",
            &format!("Provider instance {instance_id} was not found."),
        ));
    };
    if placeholder["driver"] != "acpRegistry" {
        return Err(operation_error(
            "session_list_unsupported",
            &format!("Provider instance {instance_id} does not expose ACP session management."),
        ));
    }
    let instance = settings
        .get("providerInstances")
        .and_then(|instances| instances.get(instance_id))
        .cloned()
        .unwrap_or(Value::Null);
    let caches = config.caches_dir();
    let instance =
        super::acp_registry_install::launchable(&config.base_dir, &caches, &instance).await?;
    let snapshot = super::status::cached_snapshot(&caches, instance_id).unwrap_or(Value::Null);
    Ok((instance, snapshot))
}

fn bounded_text(text: &str, max: usize) -> String {
    text.chars().take(max).collect()
}

fn bounded_opaque(value: &Value, max: usize) -> Option<String> {
    value
        .as_str()
        .filter(|text| !text.is_empty() && text.chars().count() <= max)
        .map(str::to_owned)
}

fn bounded_path(value: &Value, max: usize) -> Option<String> {
    value
        .as_str()
        .filter(|text| !text.trim().is_empty() && text.chars().count() <= max)
        .map(str::to_owned)
}

/// `normalizeAcpRegistryWebUrl`.
fn web_url(value: &Value) -> Option<String> {
    let text = value.as_str()?;
    let url = reqwest::Url::parse(text).ok()?;
    matches!(url.scheme(), "http" | "https").then(|| url.to_string())
}

async fn bound_thread(providers: &Providers, thread_id: &str) -> Option<acp_import::Bound> {
    let id = thread_id.to_owned();
    let found = providers
        .engine()
        .read(move |connection| acp_import::bound(connection, &id))
        .await;
    found.ok().flatten()
}

/// `findOwner`.
pub(super) async fn find_owner(
    providers: &Providers,
    instance_id: &str,
    session_id: &str,
) -> Option<String> {
    let (instance, session) = (instance_id.to_owned(), session_id.to_owned());
    providers
        .engine()
        .read(move |connection| {
            use rusqlite::OptionalExtension;
            connection
                .query_row(
                    "SELECT provider.thread_id FROM orchestration_v2_projection_provider_threads AS provider
                     JOIN orchestration_v2_projection_threads AS thread ON thread.thread_id = provider.thread_id
                     WHERE provider.driver = 'acpRegistry' AND provider.provider_instance_id = ?1
                       AND json_extract(provider.payload_json, '$.nativeThreadRef.nativeId') = ?2
                       AND thread.deleted_at IS NULL
                     ORDER BY thread.updated_at DESC LIMIT 1",
                    [&instance, &session],
                    |row| row.get::<_, String>(0),
                )
                .optional()
        })
        .await
        .ok()
        .flatten()
}

/// `importedThreadId`.
pub(super) fn imported_thread_id(instance_id: &str, session_id: &str) -> String {
    format!(
        "thread:provider:acpRegistry:provider-instance:{}:native-thread:{}",
        ids::enc(instance_id),
        ids::enc(session_id)
    )
}

/// The thread that has the session, else the id an import would give it.
async fn owner_thread(providers: &Providers, instance_id: &str, session_id: &str) -> String {
    find_owner(providers, instance_id, session_id)
        .await
        .unwrap_or_else(|| imported_thread_id(instance_id, session_id))
}

const MAX_LISTED_SESSIONS: usize = 256;
const MAX_CONTINUATIONS: usize = 16;
const CONTINUATION_TTL: Duration = Duration::from_secs(10 * 60);
const CONTINUATION_PREFIX: &str = "t3-sessions-";

/// The rest of one agent page, behind a short-lived cursor (`AcpRegistrySessionPages`).
struct Continuation {
    instance_id: String,
    token: String,
    cwd: String,
    listed: Value,
    expires_at: Instant,
}

fn continuations() -> &'static std::sync::Mutex<Vec<Continuation>> {
    static PAGES: OnceLock<std::sync::Mutex<Vec<Continuation>>> = OnceLock::new();
    PAGES.get_or_init(Default::default)
}

fn pages() -> std::sync::MutexGuard<'static, Vec<Continuation>> {
    continuations()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// `forgetSession`: a deleted session leaves every page kept for its instance.
fn forget_session(instance_id: &str, session_id: &str) {
    for entry in pages().iter_mut() {
        if entry.instance_id != instance_id {
            continue;
        }
        if let Some(sessions) = entry.listed["sessions"].as_array_mut() {
            sessions.retain(|session| session["sessionId"] != session_id);
        }
    }
}

async fn list_sessions(providers: &Providers, input: &Value) -> Result<Value, Value> {
    let instance_id = str_field(input, "instanceId").unwrap_or_default();
    let cwd = project_root(providers, str_field(input, "projectId").unwrap_or_default()).await?;
    let (instance, snapshot) = session_manager(providers, instance_id).await?;
    if snapshot["nativeSessions"]["canList"] != true {
        return Err(operation_error(
            "session_list_unsupported",
            "The ACP agent does not advertise session listing.",
        ));
    }
    // Agents may return more sessions in one page than a result carries: the rest stays behind
    // a short-lived cursor, so a list that changes between pages can neither repeat nor hide one.
    let cursor = str_field(input, "cursor").map(str::to_owned);
    let now = Instant::now();
    let stored = cursor.as_ref().and_then(|cursor| {
        pages()
            .iter()
            .find(|entry| entry.instance_id == instance_id && entry.token == *cursor)
            .map(|entry| (entry.cwd.clone(), entry.listed.clone(), entry.expires_at))
    });
    let listed = match stored {
        Some((stored_cwd, _, expires_at)) if stored_cwd != cwd || expires_at <= now => {
            return Err(operation_error(
                "probe_failed",
                "The ACP session list expired. List sessions again.",
            ));
        }
        Some((_, listed, _)) => listed,
        None => {
            list_agent_sessions(instance_id, &instance, &cwd, input.get("cursor").cloned()).await?
        }
    };
    let mut listed = listed;
    let total = listed["sessions"].as_array().map_or(0, Vec::len);
    if total > MAX_LISTED_SESSIONS {
        let token = format!("{CONTINUATION_PREFIX}{}", uuid::Uuid::new_v4());
        let mut rest = listed.clone();
        if let Some(sessions) = rest["sessions"].as_array_mut() {
            sessions.drain(..MAX_LISTED_SESSIONS);
        }
        {
            let mut pages = pages();
            pages.retain(|entry| entry.instance_id != instance_id || entry.expires_at > now);
            let kept = pages
                .iter()
                .filter(|entry| entry.instance_id == instance_id)
                .count();
            let mut excess = kept.saturating_sub(MAX_CONTINUATIONS - 1);
            pages.retain(|entry| {
                if excess > 0 && entry.instance_id == instance_id {
                    excess -= 1;
                    return false;
                }
                true
            });
            pages.push(Continuation {
                instance_id: instance_id.to_owned(),
                token: token.clone(),
                cwd: cwd.clone(),
                listed: rest,
                expires_at: now + CONTINUATION_TTL,
            });
        }
        if let Some(sessions) = listed["sessions"].as_array_mut() {
            sessions.truncate(MAX_LISTED_SESSIONS);
        }
        if let Some(fields) = listed.as_object_mut() {
            fields.remove("longNextCursor");
        }
        listed["nextCursor"] = json!(token);
    }
    for session in listed["sessions"].as_array_mut().into_iter().flatten() {
        let session_id = str_field(session, "sessionId")
            .unwrap_or_default()
            .to_owned();
        let thread_id = owner_thread(providers, instance_id, &session_id).await;
        let bound = bound_thread(providers, &thread_id).await;
        session["importedThreadId"] = json!(bound.as_ref().map(|_| thread_id));
        if bound.is_some_and(|bound| bound.is_pending) {
            session["nativeHistoryPending"] = json!(true);
        }
    }
    Ok(listed)
}

/// `listAcpRegistrySessions` (the probe): one `session/list` page from the agent.
async fn list_agent_sessions(
    instance_id: &str,
    instance: &Value,
    cwd: &str,
    cursor: Option<Value>,
) -> Result<Value, Value> {
    let request_cwd = cwd.to_owned();
    let listed = with_agent(
        instance_id,
        instance,
        cwd,
        Operation::List,
        ("probe_failed", "The ACP session list request timed out."),
        |client, initialized| async move {
            if initialized["agentCapabilities"]["sessionCapabilities"]["list"].is_null() {
                return Err(unsupported("session/list"));
            }
            let mut params = json!({"cwd": request_cwd});
            if let Some(cursor) = cursor {
                params["cursor"] = cursor;
            }
            let listed = client.request("session/list", params).await?;
            let caps = &initialized["agentCapabilities"];
            Ok(
                json!({"listed": listed, "canLoad": caps["loadSession"] == true,
                "canResume": !caps["sessionCapabilities"]["resume"].is_null(),
                "canDelete": !caps["sessionCapabilities"]["delete"].is_null()}),
            )
        },
    )
    .await?;
    let next = listed["listed"]["nextCursor"].as_str().map(str::to_owned);
    if next
        .as_ref()
        .is_some_and(|c| c.chars().count() > SESSION_CURSOR_MAX_LENGTH)
    {
        return Err(operation_error(
            "probe_failed",
            "The ACP agent returned a session page cursor that is too long.",
        ));
    }
    let mut sessions = Vec::new();
    for session in listed["listed"]["sessions"]
        .as_array()
        .into_iter()
        .flatten()
    {
        let (Some(session_id), Some(cwd)) = (
            bounded_opaque(&session["sessionId"], 1_024),
            bounded_path(&session["cwd"], 4_096),
        ) else {
            continue;
        };
        let directories: Vec<String> = session["additionalDirectories"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|d| bounded_path(d, 4_096))
            .take(32)
            .collect();
        let text = |value: &Value, max| {
            value
                .as_str()
                .map(|t| bounded_text(t, max))
                .filter(|t| !t.is_empty())
        };
        sessions.push(json!({
            "sessionId": session_id,
            "cwd": cwd,
            "additionalDirectories": directories,
            "title": text(&session["title"], 1_024),
            "updatedAt": text(&session["updatedAt"], 128),
        }));
    }
    let long = next
        .as_ref()
        .is_some_and(|c| c.chars().count() > LEGACY_SESSION_CURSOR_MAX_LENGTH);
    let mut result = json!({
        "sessions": sessions,
        "nextCursor": if long { Value::Null } else { json!(next) },
        "canLoad": listed["canLoad"],
        "canResume": listed["canResume"],
        "canDelete": listed["canDelete"],
    });
    if long {
        result["longNextCursor"] = json!(next);
    }
    Ok(result)
}

async fn delete_session(providers: &Providers, input: &Value) -> Result<Value, Value> {
    let _alone = acp_import::MUTATION.lock().await;
    let instance_id = str_field(input, "instanceId").unwrap_or_default();
    let session_id = str_field(input, "sessionId").unwrap_or_default().to_owned();
    let session_id_for_pages = session_id.clone();
    let cwd = project_root(providers, str_field(input, "projectId").unwrap_or_default()).await?;
    let (instance, snapshot) = session_manager(providers, instance_id).await?;
    if snapshot["nativeSessions"]["canDelete"] != true {
        return Err(operation_error(
            "session_delete_unsupported",
            "The ACP agent does not advertise session deletion.",
        ));
    }
    let thread_id = owner_thread(providers, instance_id, &session_id).await;
    if bound_thread(providers, &thread_id).await.is_some() {
        return Err(operation_error(
            "session_delete_failed",
            "Delete the imported T3 thread before deleting its native ACP session.",
        ));
    }
    with_agent(
        instance_id,
        &instance,
        &cwd,
        Operation::Delete,
        (
            "session_delete_failed",
            "The ACP session delete request timed out.",
        ),
        |client, initialized| async move {
            if initialized["agentCapabilities"]["sessionCapabilities"]["delete"].is_null() {
                return Err(unsupported("session/delete"));
            }
            client
                .request("session/delete", json!({"sessionId": session_id}))
                .await
        },
    )
    .await?;
    forget_session(instance_id, &session_id_for_pages);
    Ok(json!({"deleted": true}))
}

async fn providers_list(instance_id: &str, instance: &Value, cwd: &str) -> Result<Value, Value> {
    let listed = with_agent(
        instance_id,
        instance,
        cwd,
        Operation::ProvidersList,
        (
            "providers_list_failed",
            "The ACP provider list request timed out.",
        ),
        |client, initialized| async move {
            if initialized["agentCapabilities"]["providers"].is_null() {
                return Err(unsupported("provider configuration"));
            }
            client.request("providers/list", json!({})).await
        },
    )
    .await?;
    let providers: Vec<Value> = listed["providers"]
        .as_array()
        .into_iter()
        .flatten()
        .take(64)
        .filter_map(|provider| {
            let provider_id = bounded_opaque(&provider["providerId"], 256)?;
            let supported: Vec<String> = provider["supported"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|p| bounded_opaque(p, 64))
                .take(16)
                .collect();
            let current = &provider["current"];
            let current = match (
                bounded_opaque(&current["apiType"], 64),
                web_url(&current["baseUrl"]),
            ) {
                (Some(api_type), Some(base_url)) if !current.is_null() => {
                    json!({"apiType": api_type, "baseUrl": base_url})
                }
                _ => Value::Null,
            };
            Some(json!({"providerId": provider_id, "supported": supported,
                "required": provider["required"] == true, "current": current}))
        })
        .collect();
    Ok(json!({"providers": providers}))
}

async fn list_providers(providers: &Providers, input: &Value) -> Result<Value, Value> {
    let instance_id = str_field(input, "instanceId").unwrap_or_default();
    let cwd = project_root(providers, str_field(input, "projectId").unwrap_or_default()).await?;
    let (instance, snapshot) = session_manager(providers, instance_id).await?;
    if snapshot["configurableProviders"] != true {
        return Err(operation_error(
            "providers_unsupported",
            "The ACP agent does not advertise provider configuration.",
        ));
    }
    providers_list(instance_id, &instance, &cwd).await
}

/// `closeInstance` + the configuration request, then `refreshInstance`.
async fn configure_provider(
    providers: &Arc<Providers>,
    input: &Value,
    disable: bool,
) -> Result<Value, Value> {
    let instance_id = str_field(input, "instanceId").unwrap_or_default();
    let provider_id = str_field(input, "providerId")
        .unwrap_or_default()
        .to_owned();
    let cwd = project_root(providers, str_field(input, "projectId").unwrap_or_default()).await?;
    let (instance, _) = session_manager(providers, instance_id).await?;
    if !disable
        && input["headers"]
            .as_object()
            .is_some_and(|headers| headers.len() > 32)
    {
        return Err(operation_error(
            "provider_configuration_failed",
            "ACP provider configuration accepts at most 32 headers.",
        ));
    }
    let listed = providers_list(instance_id, &instance, &cwd).await?;
    let provider = listed["providers"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|candidate| candidate["providerId"] == provider_id.as_str())
        .cloned();
    let api_type = str_field(input, "apiType").unwrap_or_default().to_owned();
    if disable {
        match &provider {
            None => {
                return Err(operation_error(
                    "provider_configuration_failed",
                    &format!("Provider {provider_id} was not advertised by the ACP agent."),
                ));
            }
            Some(provider) if provider["required"] == true => {
                return Err(operation_error(
                    "provider_configuration_failed",
                    &format!("Provider {provider_id} is required and cannot be disabled."),
                ));
            }
            Some(_) => {}
        }
    } else if !provider.as_ref().is_some_and(|p| {
        p["supported"]
            .as_array()
            .is_some_and(|s| s.iter().any(|t| t == api_type.as_str()))
    }) {
        return Err(operation_error(
            "provider_configuration_failed",
            &format!("Provider {provider_id} does not support {api_type}."),
        ));
    }
    providers.close_instance_sessions(instance_id).await;
    let request = if disable {
        json!({"providerId": provider_id})
    } else {
        let mut request =
            json!({"providerId": provider_id, "apiType": api_type, "baseUrl": input["baseUrl"]});
        if let Some(headers) = input.get("headers") {
            request["headers"] = headers.clone();
        }
        request
    };
    let (operation, method, timeout) = if disable {
        (
            Operation::ProvidersDisable,
            "providers/disable",
            "The ACP provider disable request timed out.",
        )
    } else {
        (
            Operation::ProvidersSet,
            "providers/set",
            "The ACP provider configuration request timed out.",
        )
    };
    with_agent(
        instance_id,
        &instance,
        &cwd,
        operation,
        ("provider_configuration_failed", timeout),
        |client, initialized| async move {
            if initialized["agentCapabilities"]["providers"].is_null() {
                return Err(unsupported("provider configuration"));
            }
            client.request(method, request).await
        },
    )
    .await?;
    providers.status.forget_test(instance_id);
    super::auth::refresh(providers, Some(instance_id)).await;
    Ok(if disable {
        json!({"disabled": true})
    } else {
        json!({"configured": true})
    })
}

async fn logout(providers: &Arc<Providers>, input: &Value) -> Result<Value, Value> {
    let instance_id = str_field(input, "instanceId").unwrap_or_default();
    let (instance, snapshot) = session_manager(providers, instance_id).await?;
    if snapshot["auth"]["canLogout"] != true {
        return Err(operation_error(
            "logout_unsupported",
            "The ACP agent does not advertise logout.",
        ));
    }
    providers.close_instance_sessions(instance_id).await;
    let cwd = providers.engine().config.cwd.display().to_string();
    with_agent(
        instance_id,
        &instance,
        &cwd,
        Operation::Logout,
        ("probe_failed", "The ACP logout request timed out."),
        |client, initialized| async move {
            if initialized["agentCapabilities"]["auth"]["logout"].is_null() {
                return Err(unsupported("logout"));
            }
            client.request("logout", json!({})).await
        },
    )
    .await?;
    let caches = providers.engine().config.caches_dir();
    super::acp_sign_in::Confirmed::of(&caches, instance_id, &instance).set(false);
    super::status_acp::forget_learned(&caches, instance_id);
    providers.status.forget_test(instance_id);
    super::auth::refresh(providers, Some(instance_id)).await;
    Ok(json!({"loggedOut": true}))
}

/// The ACP Registry RPCs this module answers, by method.
pub(crate) async fn handle(
    providers: &Arc<Providers>,
    tag: &str,
    input: &Value,
) -> Result<Value, Value> {
    match tag {
        "server.listAcpRegistrySessions" => list_sessions(providers, input).await,
        "server.deleteAcpRegistrySession" => delete_session(providers, input).await,
        "server.listAcpRegistryProviders" => list_providers(providers, input).await,
        "server.setAcpRegistryProvider" => configure_provider(providers, input, false).await,
        "server.disableAcpRegistryProvider" => configure_provider(providers, input, true).await,
        "server.logoutAcpRegistry" => logout(providers, input).await,
        // No URL sign-in waits for consent in this server (`acceptUrlAuthentication`).
        "server.acceptAcpRegistryUrlAuth" => Ok(json!({"accepted": false})),
        _ => Err(operation_error(
            "probe_failed",
            &format!("Unknown ACP Registry request {tag}."),
        )),
    }
}
