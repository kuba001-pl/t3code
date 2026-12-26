//! Server host RPCs: `server.*` settings and lifecycle, `subscribeServerConfig`,
//! `subscribeServerLifecycle`, client activity, HTML preview themes, and the secret and feedback
//! request answers (`apps/server/src/ws.ts`). Scopes follow `RpcAuthorization.ts`.

pub mod access;
pub mod agent_mcp;
mod agent_sessions;
pub mod agent_tools;
pub mod assets;
pub mod background;
pub mod checks;
pub mod cleanup;
pub mod desktop_app;
pub mod host_resources;
pub mod keybindings;
pub mod lifecycle;
pub mod local_servers;
pub mod login_shell;
pub mod managed_policy;
mod managed_providers;
mod managed_settings;
pub mod mcp_client_oauth;
pub mod mcp_gateway;
pub mod mcp_relay;
pub mod pressure;
pub mod preview;
pub mod preview_tunnel;
pub mod relay_client;
pub mod release;
pub mod self_update;
pub mod server_browser;
pub mod server_icons;
pub mod settings;
pub mod settings_file;
pub(crate) mod settings_migration;
pub mod settings_patch;
pub(crate) mod settings_schema;
pub mod settings_secrets;
pub mod shell_environment;
pub mod source_control_discovery;
pub mod storage;
pub mod telemetry;
pub mod tools_list;
pub mod triage;
pub mod usage;
pub mod usage_sources;

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use futures_util::future::{BoxFuture, FutureExt as _};
use futures_util::stream::{FuturesUnordered, StreamExt as _};
use serde_json::{Map, Value, json};

use crate::SharedState;
use crate::auth::Session;
use crate::discovery::Found;
use crate::provider::workspace_snapshots::OnDemand;
use crate::rpc::Reply;
use crate::server_config;
use crate::workspace::wire::{die, fail, require, success};

const READ: &str = "orchestration:read";
const OPERATE: &str = "orchestration:operate";
const SETTINGS_WRITE: &str = "settings:write";
const PROVIDERS_MANAGE: &str = "providers:manage";
const ACCESS_WRITE: &str = "access:write";

/// Host-wide state for these RPCs.
pub struct HostState {
    pub settings: Arc<settings::SettingsStore>,
    pub connections: access::Connections,
    lifecycle: Vec<Value>,
    preview_themes: Mutex<HashMap<String, Vec<(u64, Value)>>>,
    next_theme: std::sync::atomic::AtomicU64,
    pub cleanup: cleanup::Cleanup,
    pub database_storage: storage::DatabaseStorage,
    /// `{keybindings, issues}` after each keybindings write (`Keybindings.streamChanges`).
    keybinding_changes: tokio::sync::broadcast::Sender<Value>,
    /// Usage limits from hubs and quota servers.
    pub usage_sources: usage_sources::Sources,
    /// The agent sessions the last scan found.
    agent_sessions: agent_sessions::Cache,
    /// Browser tabs the clients show.
    pub previews: Arc<preview::Previews>,
    /// What startup opened for the folder it runs in, for the welcome event.
    pub bootstrap_targets: std::sync::OnceLock<Map<String, Value>>,
    /// How the update that led to this server went, for the ready event.
    pub update_outcome: std::sync::OnceLock<Value>,
    pub browser_profiles: Arc<preview::Profiles>,
    pub browser: Arc<server_browser::ServerBrowser>,
}

impl HostState {
    pub fn new(config: &crate::config::ServerConfig, environment: &Value) -> Self {
        let previews = Arc::new(preview::Previews::default());
        let profiles = Arc::new(preview::Profiles::new(&config.state_dir));
        Self {
            settings: Arc::new(
                settings::SettingsStore::new(config.settings_path(), config.secrets_dir())
                    .with_database(config.db_path()),
            ),
            connections: access::Connections::default(),
            lifecycle: lifecycle::events(config, environment, &crate::time::now_iso()),
            preview_themes: Mutex::new(HashMap::new()),
            next_theme: std::sync::atomic::AtomicU64::new(0),
            cleanup: cleanup::Cleanup::default(),
            database_storage: Default::default(),
            keybinding_changes: tokio::sync::broadcast::channel(8).0,
            usage_sources: usage_sources::Sources::default(),
            agent_sessions: agent_sessions::Cache::default(),
            browser: server_browser::ServerBrowser::new(config, previews.clone(), profiles.clone()),
            previews,
            browser_profiles: profiles,
            bootstrap_targets: Default::default(),
            update_outcome: Default::default(),
        }
    }

    /// The HTML preview palette the latest viewer of `thread_id` reported (`ThreadViewers`).
    pub fn preview_theme(&self, thread_id: &str) -> Option<Value> {
        let themes = self.preview_themes.lock().expect("preview themes");
        themes
            .get(thread_id)
            .and_then(|list| list.last())
            .map(|(_, theme)| theme.clone())
    }
}

/// `requiredScopesForServerSettingsPatch` plus the provider-instance mutation rule.
pub(crate) fn settings_update_scopes(payload: &Value) -> Vec<&'static str> {
    let empty = Map::new();
    let patch = payload
        .get("patch")
        .and_then(Value::as_object)
        .unwrap_or(&empty);
    let mut providers = false;
    let mut settings = false;
    let mut access = false;
    for key in patch.keys() {
        match key.as_str() {
            "requireConnectDeviceApproval" | "enablePreviewTunnel" => access = true,
            "providers" | "providerInstances" | "usageLimitSources" | "textGenerators"
            | "secretProviders" | "mcpServers" => providers = true,
            _ => settings = true,
        }
    }
    if contains_secret_reference(&Value::Object(patch.clone())) {
        providers = true;
    }
    if patch
        .get("secretProviders")
        .and_then(Value::as_object)
        .is_some_and(|entries| entries.values().any(Value::is_null))
    {
        settings = true;
    }
    let project_overrides = patch
        .get("projectSettingsOverrides")
        .and_then(Value::as_object);
    if project_overrides.is_some_and(|entries| {
        entries.values().any(|entry| {
            entry
                .get("mcpServers")
                .and_then(Value::as_object)
                .is_some_and(|servers| servers.values().any(|s| s.get("transport").is_some()))
        })
    }) {
        providers = true;
    }
    let carries_scripts = patch.contains_key("defaultProjectScripts")
        || patch
            .get("projectScriptOverrides")
            .and_then(Value::as_object)
            .is_some_and(|m| m.values().any(|v| !v.is_null()))
        || project_overrides.is_some_and(|entries| {
            entries
                .values()
                .any(|e| e.get("defaultProjectScripts").is_some())
        });
    let mut scopes = Vec::new();
    if settings || (!providers && !access) {
        scopes.push(SETTINGS_WRITE);
    }
    if providers {
        scopes.push(PROVIDERS_MANAGE);
    }
    if access {
        scopes.push(ACCESS_WRITE);
    }
    if carries_scripts {
        scopes.push(OPERATE);
    }
    if payload.get("providerInstanceMutation").is_some() {
        if patch.is_empty() {
            return vec![PROVIDERS_MANAGE];
        }
        if !scopes.contains(&PROVIDERS_MANAGE) {
            scopes.push(PROVIDERS_MANAGE);
        }
    }
    scopes
}

/// `containsSecretReference`.
fn contains_secret_reference(value: &Value) -> bool {
    match value {
        Value::Object(map) => {
            crate::settings_redaction::is_secret_reference(value)
                || map.values().any(contains_secret_reference)
        }
        Value::Array(items) => items.iter().any(contains_secret_reference),
        _ => false,
    }
}

fn scopes(tag: &str, payload: &Value) -> Option<Vec<&'static str>> {
    Some(match tag {
        "server.getSettings"
        | "subscribeServerConfig"
        | "subscribeServerLifecycle"
        | "server.reportClientActivity"
        | "subscribeHtmlPreviewTheme"
        | "server.discoverSourceControl"
        | "server.getNpmRelease"
        | "server.getProviderRuntimeModeLimits"
        | "server.getHostResources"
        | "server.getDatabaseStorage"
        | "server.getStorageCleanupReport"
        | "tools.list"
        | "mcpGateway.servers"
        | "mcpGateway.serverIcons" => vec![READ],
        "server.runStorageCleanup" | "server.upsertKeybinding" | "server.removeKeybinding" => {
            vec![SETTINGS_WRITE]
        }
        "server.reclaimDatabaseSpace"
        | "server.updateServer"
        | "server.updateServerWithProgress"
        | "server.commitDesktopUpdate" => vec!["environment:maintain"],
        // `clientRpcRequiredScopes`: a check resolves a caller-named reference for providers.
        "server.checkSecretSource" => vec![SETTINGS_WRITE, PROVIDERS_MANAGE],
        "server.checkOtlpEndpoint" => vec![SETTINGS_WRITE],
        "server.listTextGeneratorModels" => {
            if payload.get("config").is_some_and(contains_secret_reference) {
                vec![SETTINGS_WRITE, PROVIDERS_MANAGE]
            } else {
                vec![SETTINGS_WRITE]
            }
        }
        "tools.agentMcpServers"
        | "mcpGateway.signIn.start"
        | "mcpGateway.signIn.complete"
        | "mcpGateway.signOut"
        | "provider.mcpSignIn.start"
        | "provider.consumeResetCredit"
        | "provider.mcpSignIn.complete" => vec![PROVIDERS_MANAGE],
        "server.prepareTriage" | "provider.uploadFeedback" => vec![OPERATE],
        "cloud.getRelayClientStatus" => vec!["relay:read"],
        "cloud.installRelayClient" => vec!["relay:write"],
        "server.updateSettings" => settings_update_scopes(payload),
        "subscribeAuthAccess" => vec!["access:read"],
        "secrets.answerRequest" => {
            if payload.get("answer").and_then(|a| a.get("type")) == Some(&json!("reference")) {
                vec![OPERATE, PROVIDERS_MANAGE]
            } else {
                vec![OPERATE]
            }
        }
        "agentFeedback.answerRequest" | "agentSessions.import" => vec![OPERATE],
        "agentSessions.scan" => vec![READ],
        "threadHandoff.options" => vec![READ],
        // A guest link hands thread access to someone outside, like a pairing link.
        "guestShare.create" => vec![ACCESS_WRITE, READ],
        "threadHandoff.start" | "threadHandoff.cancel" | "threadHandoff.adopt" => vec![OPERATE],
        _ => return None,
    })
}

/// Handles `tag` if it is one of this module's methods.
pub async fn dispatch(
    state: &SharedState,
    session: &Session,
    tag: &str,
    payload: &Value,
) -> Option<Reply> {
    if let Some(reply) = assets::dispatch(state, session, tag, payload).await {
        return Some(reply);
    }
    if let Some(reply) = telemetry::dispatch(state, session, tag, payload).await {
        return Some(reply);
    }
    if let Some(reply) = usage::dispatch(state, session, tag, payload).await {
        return Some(reply);
    }
    if let Some(reply) = local_servers::dispatch(state, session, tag, payload).await {
        return Some(reply);
    }
    if let Some(reply) = preview::dispatch(state, session, tag, payload).await {
        return Some(reply);
    }
    let required = scopes(tag, payload)?;
    if let Some(denied) = require(session, &required) {
        return Some(denied);
    }
    Some(match handle(state, session, tag, payload).await {
        Ok(reply) | Err(reply) => reply,
    })
}

async fn handle(
    state: &SharedState,
    session: &Session,
    tag: &str,
    payload: &Value,
) -> Result<Reply, Reply> {
    let host = &state.host;
    Ok(match tag {
        "server.getSettings" => success(settings::for_client(
            &host.settings.get(),
            session.settings_client,
        )),
        "server.updateSettings" => {
            let input = settings_schema::decode_update(payload)
                .map_err(|issues| die(issues.to_string()))?;
            let patch = input["patch"].as_object().cloned().unwrap_or_default();
            let mutation = input.get("providerInstanceMutation");
            match host.settings.update(&patch, mutation).await {
                Ok(next) => success(settings::update_result(
                    &next,
                    session.settings_client,
                    &input,
                )),
                Err(error) => fail(error.to_wire(&host.settings.path())),
            }
        }
        "subscribeServerConfig" => subscribe_server_config(state, session, payload).await,
        "subscribeServerLifecycle" => Reply::Stream(lifecycle::with_targets(
            &host.lifecycle,
            host.bootstrap_targets.get(),
            host.update_outcome.get(),
        )),
        "subscribeAuthAccess" => access::subscribe(state, &session.session_id).await,
        "server.reportClientActivity" => {
            background::get().report(&session.session_id, session.rpc_client_id, payload);
            success(Value::Null)
        }
        "subscribeHtmlPreviewTheme" => {
            let thread_id = payload
                .get("threadId")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned();
            let theme = payload.get("theme").cloned().unwrap_or(Value::Null);
            let id = host
                .next_theme
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            host.preview_themes
                .lock()
                .expect("preview themes")
                .entry(thread_id.clone())
                .or_default()
                .push((id, theme));
            let (tx, rx) = tokio::sync::mpsc::channel(1);
            let state = state.clone();
            tokio::spawn(async move {
                let _ = tx.send(vec![json!(true)]).await;
                // The viewer's palette counts until the subscriber goes away.
                tx.closed().await;
                let mut themes = state.host.preview_themes.lock().expect("preview themes");
                if let Some(list) = themes.get_mut(&thread_id) {
                    list.retain(|(entry, _)| *entry != id);
                    if list.is_empty() {
                        themes.remove(&thread_id);
                    }
                }
            });
            Reply::Feed(rx)
        }
        "server.discoverSourceControl" => success(
            source_control_discovery::discover(&state.config.cwd, &host.settings.get_hydrated())
                .await,
        ),
        "server.checkSecretSource" => {
            let source = payload.get("source").cloned().unwrap_or(Value::Null);
            let providers = &state.orchestrator.providers;
            let read = crate::provider::reconfigure::check_secret(providers, &source).await;
            success(checks::secret_check(&host.settings.get(), &source, read))
        }
        "server.checkOtlpEndpoint" => {
            success(checks::check_otlp_endpoint(&host.settings.get(), payload).await)
        }
        "server.getNpmRelease" => match checks::npm_release(payload).await {
            Ok(release) => success(release),
            Err(error) => fail(error),
        },
        "server.listTextGeneratorModels" => {
            match checks::list_text_generator_models(&host.settings.get_hydrated(), payload).await {
                Ok(result) => success(result),
                Err(error) => fail(error),
            }
        }
        "server.getProviderRuntimeModeLimits" => {
            let Some(cwd) = payload.get("cwd").and_then(Value::as_str) else {
                return Err(die("Missing key\n  at [\"cwd\"]"));
            };
            let instance_id = payload
                .get("instanceId")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let engine = &state.orchestrator.engine;
            let cwd = crate::workspace::worktree_restore::scan_directory(engine, cwd).await;
            let limits = crate::provider::mode_limits(&engine.config, instance_id, cwd.as_ref());
            success(json!({"limits": limits}))
        }
        "tools.agentMcpServers" => success(agent_mcp::list()),
        "server.prepareTriage" => match triage::prepare(state, payload).await {
            Ok(result) => success(result),
            Err(error) => fail(error),
        },
        "cloud.getRelayClientStatus" => success(state.connect.client.resolve().await.encode()),
        "cloud.installRelayClient" => relay_client::install_with_progress(state),
        "mcpGateway.servers" => success(mcp_gateway::servers(state).await),
        "mcpGateway.serverIcons" => success(mcp_gateway::server_icons(state).await),
        "provider.mcpSignIn.start" | "provider.mcpSignIn.complete" => {
            mcp_gateway::provider_sign_in(state, tag, payload).await
        }
        "provider.uploadFeedback" => crate::provider::feedback_upload::upload(state, payload).await,
        "mcpGateway.signIn.start" | "mcpGateway.signIn.complete" | "mcpGateway.signOut" => {
            mcp_gateway::sign_in(state, tag, payload).await
        }
        "tools.list" => match tools_list::list(state, payload).await {
            Ok(list) => success(list),
            Err(error) => fail(error),
        },
        "server.getHostResources" => success(
            host_resources::read_snapshot(
                &state.config.base_dir,
                &state.config.base_dir.join("worktrees"),
            )
            .await,
        ),
        "server.getDatabaseStorage" => storage::subscribe_database_storage(state),
        "server.reclaimDatabaseSpace" => match storage::request_reclaim(state).await {
            Ok(done) => success(done),
            Err(error) => fail(error),
        },
        "server.getStorageCleanupReport" => cleanup::subscribe_reports(state),
        "server.runStorageCleanup" => success(cleanup::run_now(state).await),
        "server.upsertKeybinding" | "server.removeKeybinding" => {
            let path = state.config.keybindings_path();
            let result = if tag == "server.upsertKeybinding" {
                keybindings::upsert(&path, payload)
            } else {
                keybindings::remove(&path, payload)
            };
            match result {
                Ok(result) => {
                    let loaded = keybindings::load(&path);
                    let _ = host
                        .keybinding_changes
                        .send(json!({"keybindings": loaded.keybindings, "issues": loaded.issues}));
                    success(keybindings::compact_result(result, payload))
                }
                Err(error) => fail(error),
            }
        }
        "server.updateServer" => self_update::update_server(state, payload).await,
        "server.updateServerWithProgress" => {
            self_update::update_server_with_progress(state, payload)
        }
        "server.commitDesktopUpdate" => desktop_app::commit(payload).await,
        "agentSessions.scan" | "agentSessions.import" => {
            agent_sessions::dispatch(state, tag, payload).await
        }
        "provider.consumeResetCredit" => usage_sources::consume_reset_credit(state, payload).await,
        "secrets.answerRequest" => answer_secret_request(state, payload).await,
        "guestShare.create" => {
            let thread_id = match payload.get("threadId") {
                None => return Err(die("Missing key\n  at [\"threadId\"]")),
                Some(Value::String(id)) => {
                    use crate::orchestration::search::js;
                    js::string(js::trim(&js::u16s(id)))
                }
                Some(_) => return Err(die("Expected string\n  at [\"threadId\"]")),
            };
            if thread_id.is_empty() {
                return Err(die("Expected a non-blank string\n  at [\"threadId\"]"));
            }
            match crate::guest::create(state, &thread_id).await {
                Ok(result) => success(result),
                Err(reason) => fail(json!({"_tag": "GuestShareCreateError", "reason": reason})),
            }
        }
        "threadHandoff.options"
        | "threadHandoff.start"
        | "threadHandoff.cancel"
        | "threadHandoff.adopt" => thread_handoff(state, tag, payload).await,
        "agentFeedback.answerRequest" => match crate::feedback::answer(state, payload).await {
            Ok(()) => success(Value::Null),
            Err(error) => {
                use crate::feedback::AnswerError;
                let (reason, cause) = match error {
                    AnswerError::LoadFailed(cause) => ("load_failed", cause),
                    AnswerError::NotFound => ("not_found", None),
                    AnswerError::AlreadyAnswered => ("already_answered", None),
                    AnswerError::FeedbackOff => ("feedback_off", None),
                    AnswerError::RecordFailed => ("record_failed", None),
                };
                // `AgentFeedbackRequestError` field order: reason, then cause.
                let mut error = json!({"_tag": "AgentFeedbackRequestError", "reason": reason});
                if let Some(cause) = cause {
                    error["cause"] = cause;
                }
                fail(error)
            }
        },
        _ => return Err(die(format!("Unknown request tag: {tag}"))),
    })
}

/// The snapshot event with these redacted settings, `compact` being sparse settings and only the
/// keybindings that differ from the defaults.
fn config_snapshot(
    state: &SharedState,
    session: &Session,
    payload: &Value,
    (sparse, overrides_only): (bool, bool),
    settings: &Map<String, Value>,
    found: Found,
) -> Value {
    let mut first = server_config::first_event(&state.config_inputs(session, found), payload);
    let loaded = keybindings::load(&state.config.keybindings_path());
    let compacted = overrides_only
        .then(|| keybindings::extract_overrides(&loaded.keybindings))
        .flatten();
    // `compactSnapshot` only when something was compacted (`withCompactServerConfigStream`).
    first["type"] = json!(if sparse || compacted.is_some() {
        "compactSnapshot"
    } else {
        "snapshot"
    });
    // The snapshot carries the decoded settings, sparse only for a sparse subscriber.
    if let Some(snapshot) = first["config"].as_object_mut() {
        snapshot.remove("keybindingsOverridesOnly");
        let is_compacted = compacted.is_some();
        snapshot.insert(
            "keybindings".into(),
            compacted.unwrap_or_else(|| loaded.keybindings.clone()),
        );
        if is_compacted {
            snapshot.insert("keybindingsOverridesOnly".into(), json!(true));
        }
        snapshot.insert("issues".into(), loaded.issues.clone());
        snapshot.remove("settings");
        snapshot.remove("sparseSettings");
        if sparse {
            snapshot.insert(
                "sparseSettings".into(),
                Value::Object(settings::encode_sparse(settings)),
            );
        } else {
            snapshot.insert("settings".into(), Value::Object(settings.clone()));
        }
    }
    first
}

/// What was still being looked for when the snapshot went out.
enum Late {
    Targets(Vec<Value>),
    Endpoints(Vec<Value>),
}

/// `subscribeServerConfig`: the snapshot, then provider statuses after each probe round and the
/// settings after each change (`settingsPatched` for sparse subscribers).
async fn subscribe_server_config(state: &SharedState, session: &Session, payload: &Value) -> Reply {
    let (tx, rx) = tokio::sync::mpsc::channel(8);
    let client = session.settings_client;
    let sparse = payload.get("sparseSettings") == Some(&json!(true))
        && payload
            .get("settingsDefaultsDigest")
            .and_then(Value::as_str)
            == Some(settings::defaults_digest());
    let mut rounds = state.orchestrator.providers.status.subscribe();
    let mut changes = state.host.settings.subscribe();
    let config = state.config.clone();
    let machine_descriptor = state.machine_descriptor.clone();
    let mut last_sent = crate::settings_redaction::redact(&state.host.settings.get(), client);
    let overrides_only = payload.get("keybindingsOverridesOnly") == Some(&json!(true))
        && payload
            .get("keybindingsDefaultsDigest")
            .and_then(Value::as_str)
            == Some(keybindings::defaults_digest());
    let mut keybinding_changes = state.host.keybinding_changes.subscribe();
    let mut pressure =
        (payload.get("hostPressure") == Some(&json!(true))).then(|| pressure::subscribe(state));
    let mut themes = (payload.get("environmentThemes") == Some(&json!(true)))
        .then(|| crate::mcp::tools::theme::Changes::new(state));
    let snapshot = {
        let (state, session, payload) = (state.clone(), session.clone(), payload.clone());
        move |settings: &Map<String, Value>, found: &Found| {
            config_snapshot(
                &state,
                &session,
                &payload,
                (sparse, overrides_only),
                settings,
                found.clone(),
            )
        }
    };
    let discovery = state.discovery.clone();
    let mut found = Found {
        remote_open_targets: discovery.known_targets().unwrap_or_default(),
        direct_endpoints: discovery.available_endpoints().await,
    };
    // What the snapshot misses follows it.
    let mut late: FuturesUnordered<BoxFuture<'static, Late>> = FuturesUnordered::new();
    let (targets, endpoints) = (discovery.clone(), discovery);
    late.push(async move { Late::Targets(targets.settled_targets().await) }.boxed());
    late.push(async move { Late::Endpoints(endpoints.endpoints().await) }.boxed());
    let discovery_deltas = payload.get("discoveryDeltas") == Some(&json!(true));
    let on_demand = OnDemand::of(payload);
    let status = state.orchestrator.providers.status.clone();
    let mut first = snapshot(&last_sent, &found);
    let mut label = first["config"]["environment"]["label"].clone();
    let sources = &state.host.usage_sources;
    let mut usage =
        (payload.get("usageLimitSources") == Some(&json!(true))).then(|| sources.subscribe());
    let mut last_usage: Option<Vec<Value>> = None;
    let stamps_only = payload.get("checkStampDeltas") == Some(&json!(true));
    // Limits a source reports put `/usage-limits` in the provider lists.
    let mut coverage =
        (payload.get("usageLimitsCommand") == Some(&json!(true))).then(|| sources.subscribe());
    let for_client = move |providers: &mut [Value], usage: Option<&[Value]>| {
        status.attach_workspaces(providers);
        if let Some(usage) = usage {
            usage_sources::with_commands(providers, usage);
        }
        on_demand.trim(providers);
    };
    if let Some(providers) = first["config"]["providers"].as_array_mut() {
        let usage = coverage.as_mut().map(|usage| usage.borrow_and_update());
        for_client(providers, usage.as_ref().map(|usage| usage.as_slice()));
    }
    let trim = for_client.clone();
    let whole = move |settings: &Map<String, Value>, found: &Found, usage: Option<&[Value]>| {
        let mut event = snapshot(settings, found);
        if let Some(providers) = event["config"]["providers"].as_array_mut() {
            trim(providers, usage);
        }
        event
    };
    // Provider lists already sent are not sent again (`Stream.changesWith`), and a burst of
    // changes sends only its last list (`PROVIDER_STATUS_DEBOUNCE_MS`).
    let mut last_providers = first["config"]["providers"].clone();
    let mut providers_due: Option<tokio::time::Instant> = None;
    tokio::spawn(async move {
        if tx.send(vec![first]).await.is_err() {
            return;
        }
        loop {
            let event = tokio::select! {
                Some(()) = async {
                    tokio::select! {
                        changed = rounds.changed() => changed.ok(),
                        Some(changed) = async { Some(coverage.as_mut()?.changed().await) } => {
                            changed.ok()
                        }
                    }
                } => {
                    let wait = std::time::Duration::from_millis(200);
                    providers_due = Some(tokio::time::Instant::now() + wait);
                    continue;
                }
                Some(()) = async {
                    tokio::time::sleep_until(providers_due?).await;
                    Some(())
                } => {
                    providers_due = None;
                    let settings = server_config::read_settings(&config.settings_path());
                    let mut providers = server_config::read_providers(&config.caches_dir(), &settings);
                    let usage = coverage.as_ref().map(|usage| usage.borrow());
                    for_client(&mut providers, usage.as_ref().map(|usage| usage.as_slice()));
                    drop(usage);
                    let providers = Value::Array(providers);
                    if providers == last_providers {
                        continue;
                    }
                    last_providers = providers.clone();
                    json!({"version": 1, "type": "providerStatuses",
                        "payload": {"providers": providers}})
                }
                next = changes.recv() => {
                    let next = match next {
                        Ok(next) => next,
                        Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                        Err(_) => return,
                    };
                    let redacted = crate::settings_redaction::redact(&next, client);
                    // Clients read this environment's name from snapshots, so a rename resends one.
                    let renamed = crate::environment::named(&machine_descriptor, &next);
                    let event = if renamed["label"] != label {
                        label = renamed["label"].clone();
                        let usage = coverage.as_ref().map(|usage| usage.borrow());
                        let usage = usage.as_ref().map(|usage| usage.as_slice());
                        whole(&redacted, &found, usage)
                    } else if sparse {
                        json!({"version": 1, "type": "settingsPatched",
                            "payload": settings::diff_wire(&last_sent, &redacted)})
                    } else {
                        json!({"version": 1, "type": "settingsUpdated",
                            "payload": {"settings": redacted}})
                    };
                    last_sent = redacted;
                    event
                }
                Some(late) = late.next() => {
                    let (name, new, known) = match late {
                        Late::Targets(new) => {
                            ("remoteOpenTargets", new, &mut found.remote_open_targets)
                        }
                        Late::Endpoints(new) => {
                            ("directEndpoints", new, &mut found.direct_endpoints)
                        }
                    };
                    if new == *known {
                        continue;
                    }
                    known.clone_from(&new);
                    if discovery_deltas {
                        json!({"version": 1, "type": "discoveryUpdated", "payload": {name: new}})
                    } else {
                        let usage = coverage.as_ref().map(|usage| usage.borrow());
                        let usage = usage.as_ref().map(|usage| usage.as_slice());
                        whole(&last_sent, &found, usage)
                    }
                }
                change = keybinding_changes.recv() => {
                    let Ok(change) = change else {
                        continue;
                    };
                    let mut payload = change.clone();
                    if overrides_only
                        && let Some(extracted) = keybindings::extract_overrides(&change["keybindings"])
                    {
                        payload = json!({"keybindings": extracted, "issues": change["issues"],
                            "overridesOnly": true});
                    }
                    json!({"version": 1, "type": "keybindingsUpdated", "payload": payload})
                }
                Some(themes) = async { Some(themes.as_mut()?.next().await) } => {
                    json!({"version": 1, "type": "environmentThemesUpdated",
                        "payload": {"themes": themes}})
                }
                Some(sources) = async {
                    let usage = usage.as_mut()?;
                    usage.changed().await.ok()?;
                    Some(usage.borrow_and_update().clone())
                } => {
                    let stamps = last_usage
                        .as_ref()
                        .filter(|_| stamps_only)
                        .and_then(|last| usage_sources::check_stamps(last, &sources));
                    last_usage = Some(sources.clone());
                    match stamps {
                        Some(stamps) if stamps.is_empty() => continue,
                        Some(stamps) => json!({"version": 1, "type": "checkStampsUpdated",
                            "payload": {"usageLimitSources": stamps}}),
                        None => json!({"version": 1, "type": "usageLimitSourcesUpdated",
                            "payload": {"sources": usage_sources::on_wire(&sources)}}),
                    }
                }
                Some(payload) = async { pressure.as_mut()?.next().await } => {
                    json!({"version": 1, "type": "hostPressureUpdated", "payload": payload})
                }
                () = tx.closed() => return,
            };
            if tx.send(vec![event]).await.is_err() {
                return;
            }
        }
    });
    Reply::Feed(rx)
}

fn handoff_input(tag: &str, payload: &Value) -> Result<Value, String> {
    use crate::schema::{Field, Presence::*, object, trimmed};
    let id = trimmed(usize::MAX);
    let mut fields: Vec<Field<'_>> = vec![("threadId", Required, &id)];
    match tag {
        "threadHandoff.start" => {
            fields.push(("environmentId", Required, &id));
            fields.push(("projectId", Optional, &id));
            fields.push(("turnItemId", Optional, &id));
        }
        "threadHandoff.cancel" => {
            fields.push(("turnItemId", Optional, &id));
            fields.push(("handoffId", Optional, &id));
        }
        _ => {}
    }
    object(payload, "object", &fields)
}

/// `ThreadHandoff.options` / `start` / `cancel` / `adopt`.
async fn thread_handoff(state: &SharedState, tag: &str, payload: &Value) -> Reply {
    use crate::peer::handoff;
    let input = match handoff_input(tag, payload) {
        Ok(input) => input,
        Err(message) => return die(message),
    };
    let text = |key: &str| input[key].as_str();
    let thread_id = text("threadId").unwrap_or_default();
    let done = |()| json!({});
    let answer = match tag {
        "threadHandoff.options" => handoff::options(state, thread_id)
            .await
            .map(|options| json!({"options": options})),
        "threadHandoff.adopt" => handoff::adopt(state, thread_id).await.map(done),
        "threadHandoff.start" => {
            let input = handoff::Start {
                thread_id: thread_id.to_owned(),
                environment_id: text("environmentId").unwrap_or_default().to_owned(),
                project_id: text("projectId").map(str::to_owned),
                turn_item_id: text("turnItemId").map(str::to_owned),
            };
            handoff::start(state, input).await
        }
        _ => handoff::cancel(state, thread_id, text("turnItemId"), text("handoffId"))
            .await
            .map(done),
    };
    match answer {
        Ok(answer) => success(answer),
        Err(error) => fail(error.to_json()),
    }
}

/// `SecretRequests.answer`: the checks it makes, then the answer for a live run's pending card.
async fn answer_secret_request(state: &SharedState, payload: &Value) -> Reply {
    let thread_id = payload
        .get("threadId")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    let item_id = payload
        .get("turnItemId")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    let (item_type, status_key, error_tag) =
        ("secret_request", "secretStatus", "SecretRequestError");
    let lookup_thread = thread_id.clone();
    let row = state
        .read(move |connection| {
            use rusqlite::OptionalExtension;
            let thread: Option<String> = connection
                .query_row(
                    "SELECT thread_id FROM orchestration_v2_projection_threads WHERE thread_id = ?1",
                    [&lookup_thread],
                    |row| row.get(0),
                )
                .optional()?;
            if thread.is_none() {
                return Ok(None);
            }
            connection
                .query_row(
                    "SELECT thread_id, run_id, node_id, type, payload_json
                     FROM orchestration_v2_projection_turn_items WHERE turn_item_id = ?1",
                    [&item_id],
                    |row| {
                        Ok((
                            row.get::<_, String>(0)?,
                            row.get::<_, Option<String>>(1)?,
                            row.get::<_, Option<String>>(2)?,
                            row.get::<_, String>(3)?,
                            row.get::<_, String>(4)?,
                        ))
                    },
                )
                .optional()
                .map(Some)
        })
        .await;
    let reason = match row {
        Err(_) => "load_failed",
        Ok(None) => {
            return fail(json!({
                "_tag": error_tag,
                "cause": {
                    "cause": {
                        "message": format!("No orchestration projection exists for thread {thread_id}."),
                        "name": "ProjectionStoreThreadNotFoundError",
                    },
                    "message": format!("Failed to load orchestration projection for thread {thread_id}."),
                    "name": "OrchestratorProjectionError",
                },
                "reason": "load_failed",
            }));
        }
        Ok(Some(None)) => "not_found",
        Ok(Some(Some((owner, run_id, node_id, actual_type, payload_json)))) => {
            if owner != thread_id
                || actual_type != item_type
                || run_id.is_none()
                || node_id.is_none()
            {
                "not_found"
            } else {
                let item: Value = serde_json::from_str(&payload_json).unwrap_or_default();
                if item.get(status_key).and_then(Value::as_str) != Some("pending") {
                    "already_answered"
                } else {
                    let run_id = run_id.unwrap_or_default();
                    match settle_secret_answer(state, &thread_id, &run_id, &item, payload).await {
                        Ok(()) => return success(Value::Null),
                        Err(reason) => reason,
                    }
                }
            }
        }
    };
    let mut error = json!({"_tag": error_tag, "reason": reason});
    if reason == "reference_unreadable" {
        let provider = payload["answer"]["reference"]["provider"].as_str();
        error["provider"] = json!(checks::secret_provider_label(
            &state.host.settings.get(),
            provider.unwrap_or_default(),
        ));
    }
    fail(error)
}

/// A pending card's answer, while the run that asked is still live.
async fn settle_secret_answer(
    state: &SharedState,
    thread_id: &str,
    run_id: &str,
    item: &Value,
    payload: &Value,
) -> Result<(), &'static str> {
    let (tid, rid) = (thread_id.to_owned(), run_id.to_owned());
    let (project_id, run) = state
        .read(move |connection| {
            use rusqlite::OptionalExtension;
            let project: String = connection.query_row(
                "SELECT project_id FROM orchestration_v2_projection_threads WHERE thread_id = ?1",
                [&tid],
                |row| row.get(0),
            )?;
            let run: Option<String> = connection
                .query_row(
                    "SELECT payload_json FROM orchestration_v2_projection_runs WHERE run_id = ?1",
                    [&rid],
                    |row| row.get(0),
                )
                .optional()?;
            Ok((project, run))
        })
        .await
        .map_err(|_| "load_failed")?;
    let status = run
        .and_then(|text| serde_json::from_str::<Value>(&text).ok())
        .and_then(|run| run["status"].as_str().map(str::to_owned));
    match status.as_deref() {
        None | Some("completed" | "interrupted" | "failed" | "cancelled" | "rolled_back") => {
            Err("agent_stopped")
        }
        Some(_) => {
            crate::mcp::tools::secret::answer_locked(
                state,
                thread_id,
                &project_id,
                item,
                &payload["answer"],
            )
            .await
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn settings_scopes_follow_the_patch() {
        let scopes = |payload: Value| settings_update_scopes(&payload);
        assert_eq!(
            scopes(json!({"patch": {"defaultAutoPull": true}})),
            [SETTINGS_WRITE]
        );
        assert_eq!(
            scopes(json!({"patch": {"providerInstances": {}}})),
            [PROVIDERS_MANAGE]
        );
        assert_eq!(
            scopes(json!({"patch": {"enablePreviewTunnel": true}})),
            [ACCESS_WRITE]
        );
        assert_eq!(
            scopes(json!({"patch": {"defaultProjectScripts": []}})),
            [SETTINGS_WRITE, OPERATE]
        );
        assert_eq!(
            scopes(json!({"patch": {"textGenerators": {"g": {"apiKey":
                {"provider": "p", "reference": "r"}}}}})),
            [PROVIDERS_MANAGE]
        );
        assert_eq!(
            scopes(json!({"patch": {}, "providerInstanceMutation": {}})),
            [PROVIDERS_MANAGE]
        );
    }
}
