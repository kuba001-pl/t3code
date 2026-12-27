//! RPC method table: the required scope per method (`apps/server/src/auth/RpcAuthorization.ts`)
//! and the handlers this server implements. Unknown methods fail per request exactly like the
//! TS server (`Die` with `Unknown request tag: <tag>`), never with a socket-wide `Defect`.

use serde_json::{Value, json};
use t3_protocol::rpc::{CauseReason, Exit};

use crate::SharedState;
use crate::auth::{Session, legacy_parent};
use crate::mcp::tools::project_write;
use crate::orchestration::engine::CommitError;
use crate::orchestration::provider_gate;
use crate::orchestration::runtime::ProjectFailure;
use crate::orchestration::shell_wire::{self, Compact};
use crate::orchestration::thread::{ThreadReadError, read_thread_projection_slice};
use crate::orchestration::thread_stream::{self, read_opening};
use crate::orchestration::{live, shell, shell_stream, shell_trim};
use crate::schema::{Field, Presence::*, literal, object, positive, trimmed};
use crate::server_config;
use crate::workspace::wire::non_blank;

pub enum Reply {
    /// Ends the request (unary result, or a stream's failure).
    Exit(Exit),
    /// Opens a stream: these values as its first chunk, then it stays open.
    Stream(Vec<Value>),
    /// Opens a stream: these values as its first chunk, then one chunk per received batch.
    Live(Vec<Value>, live::Chunks),
    /// Opens a stream whose chunks arrive on this channel; it ends successfully when the channel
    /// closes (device state and frames).
    Feed(tokio::sync::mpsc::Receiver<Vec<Value>>),
    /// Like `Feed`, ending with the exit sent on the second channel (success when it is dropped),
    /// for streams that can fail after emitting (`git.runStackedAction`).
    FeedThenExit(
        tokio::sync::mpsc::Receiver<Vec<Value>>,
        tokio::sync::oneshot::Receiver<Exit>,
    ),
}

pub fn die(defect: impl Into<String>) -> Exit {
    Exit::Failure {
        cause: vec![CauseReason::Die {
            defect: json!(defect.into()),
        }],
    }
}

fn fail(error: Value) -> Exit {
    Exit::Failure {
        cause: vec![CauseReason::Fail { error }],
    }
}

fn success(value: Value) -> Reply {
    Reply::Exit(Exit::Success { value })
}

enum Kind {
    Unary,
    Stream,
}

/// Methods this server answers, with their required scope.
fn method(tag: &str) -> Option<(&'static str, Kind)> {
    const READ: &str = "orchestration:read";
    Some(match tag {
        "server.probe"
        | "server.getConfig"
        | "server.refreshProviders"
        | "orchestration.getArchivedShellSnapshot"
        | "orchestration.getThreadFamily"
        | "orchestration.getOlderSettledThreads"
        | "orchestration.getThreadTitles"
        | "orchestration.getThreadLinkMetadata"
        | "orchestration.getWorktreeThreadIds"
        | "orchestration.getTurnDiff"
        | "orchestration.getFullThreadDiff"
        | "orchestration.getThreadProjection"
        | "orchestration.getTurnItem"
        | "orchestration.getWorkflowScript"
        | "orchestration.getNativeChildWork"
        | "orchestration.searchThread"
        | "orchestration.searchThreads"
        | "mcpApps.toolInfo"
        | "mcpApps.readResource" => (READ, Kind::Unary),
        "orchestration.subscribeShell"
        | "orchestration.subscribeThread"
        | "orchestration.subscribePromptSuggestion"
        | "orchestration.searchThreadStream"
        | "orchestration.subscribeCommandOutput" => (READ, Kind::Stream),
        "orchestration.dispatchCommand"
        | "orchestration.launchThread"
        | "orchestration.forceStopThread"
        | "orchestration.stopWorkflow"
        | "mcpApps.callTool"
        | "mcpApps.updateModelContext"
        | "projects.mutate" => ("orchestration:operate", Kind::Unary),
        "server.updateProvider" => ("providers:manage", Kind::Unary),
        "server.searchAcpRegistry"
        | "server.listAcpRegistrySessions"
        | "server.listAcpRegistryProviders" => (READ, Kind::Unary),
        "server.importAcpRegistrySession" | "server.deleteAcpRegistrySession" => {
            ("orchestration:operate", Kind::Unary)
        }
        "provider.install.subscribe" => (READ, Kind::Stream),
        "provider.auth.subscribe" | "provider.chatgpt.handoff.subscribe" => {
            ("providers:manage", Kind::Stream)
        }
        "provider.install.start"
        | "provider.install.cancel"
        | "provider.install.remove"
        | "provider.auth.start"
        | "provider.auth.respond"
        | "provider.auth.complete"
        | "provider.auth.cancel"
        | "provider.auth.removeMethod"
        | "provider.auth.logout"
        | "provider.chatgpt.reconnect-profile"
        | "provider.chatgpt.import-profile" => ("providers:manage", Kind::Unary),
        "server.acceptAcpRegistryUrlAuth"
        | "server.setAcpRegistryProvider"
        | "server.disableAcpRegistryProvider"
        | "server.logoutAcpRegistry"
        | "server.uninstallAcpRegistryManagedBinary"
        | "server.prepareAcpRegistryAgent" => ("providers:manage", Kind::Unary),
        _ => return None,
    })
}

/// `isProviderSignOutPrompt`: `/logout` without attachments signs the provider account out.
fn is_sign_out_prompt(text: Option<&str>, attachments: Option<&Value>) -> bool {
    let no_attachments = attachments
        .and_then(Value::as_array)
        .is_none_or(Vec::is_empty);
    let trimmed = text
        .unwrap_or_default()
        .trim_matches(|c: char| c.is_whitespace() && c != '\u{85}' || c == '\u{feff}');
    no_attachments && trimmed.to_lowercase() == "/logout"
}

/// The scopes `requiredScopesForRpcCall` adds from the payload: project scripts are commands the
/// host runs (`requiredScopesForProjectMutation`), and a sign-out prompt is provider authority
/// (`sendsProviderSignOutPrompt`).
fn payload_scopes(tag: &str, payload: &Value) -> &'static [&'static str] {
    let text = |key: &str| payload.get(key).and_then(Value::as_str);
    let signs_out = match tag {
        "orchestration.launchThread" => payload
            .get("initialMessage")
            .filter(|message| message.is_object())
            .is_some_and(|message| {
                is_sign_out_prompt(
                    message.get("text").and_then(Value::as_str),
                    message.get("attachments"),
                )
            }),
        "orchestration.dispatchCommand" => match text("type") {
            Some("message.dispatch") => {
                is_sign_out_prompt(text("text"), payload.get("attachments"))
            }
            Some("queued-run.edit") => {
                payload.get("attachments").is_some()
                    && is_sign_out_prompt(text("text"), payload.get("attachments"))
            }
            Some("delegated_task.request") => is_sign_out_prompt(text("task"), None),
            _ => false,
        },
        _ => false,
    };
    if signs_out {
        return &["providers:manage"];
    }
    if tag == "projects.mutate"
        && text("type") != Some("project.delete")
        && payload.get("scripts").is_some()
    {
        return &["settings:write"];
    }
    &[]
}

/// `mutateProjectWithClone`.
pub(crate) async fn run_project_mutation(
    state: &SharedState,
    input: &serde_json::Map<String, Value>,
) -> Result<Value, ProjectFailure> {
    let text = |key: &str| input.get(key).and_then(Value::as_str).unwrap_or_default();
    let project_id = text("projectId");
    if project_id.is_empty() || text("commandId").is_empty() {
        return Err(ProjectFailure::Failed);
    }
    match text("type") {
        "project.create" => project_write::create_project(state, input).await,
        "project.update" => project_write::update_project(state, input).await,
        "project.delete" => {
            let force = input.get("force") == Some(&Value::Bool(true));
            let project =
                project_write::delete_project(state, project_id, text("commandId"), force).await?;
            // A deleted project's clone record and unfinished checkout go with it.
            crate::forge::project_clone::discard(project_id).await;
            Ok(project)
        }
        _ => Err(ProjectFailure::Failed),
    }
}

/// `projects.mutate`.
async fn mutate_project(state: &SharedState, payload: Value) -> Reply {
    let Value::Object(mut input) = payload else {
        return Reply::Exit(die("Expected ProjectMutation"));
    };
    for key in ["title", "workspaceRoot"] {
        if let Some(Value::String(text)) = input.get_mut(key) {
            *text = text.trim().to_owned();
        }
    }
    // Not in the contract: only the server's own workspace recovery asks for this check.
    input.remove("expectedMissingWorkspaceRoot");
    match run_project_mutation(state, &input).await {
        Ok(project) => success(project),
        Err(failure) => {
            let text = |key: &str| input.get(key).and_then(Value::as_str).unwrap_or_default();
            let mut error = json!({
                "_tag": "ProjectMutationError",
                "commandId": text("commandId"),
                "message": failure.message(),
            });
            if let Some(cause) = failure.cause(text("projectId")) {
                error["cause"] = cause;
            }
            Reply::Exit(fail(error))
        }
    }
}

fn authorization_error(scope: &str) -> Value {
    json!({
        "_tag": "EnvironmentAuthorizationError",
        "message": format!("The authenticated token is missing required scope: {scope}."),
        "requiredScope": legacy_parent(scope),
        "requiredPermission": scope,
    })
}

fn snapshot_error(message: impl std::fmt::Display) -> Value {
    json!({"_tag": "OrchestrationV2GetShellSnapshotError", "message": message.to_string()})
}

type SignInFeed = (
    tokio::sync::mpsc::Receiver<Vec<Value>>,
    tokio::sync::oneshot::Receiver<Value>,
);

fn sign_in_feed(opened: Result<SignInFeed, Value>) -> Reply {
    match opened {
        Ok((feed, failed)) => {
            let (exit_tx, exit_rx) = tokio::sync::oneshot::channel();
            tokio::spawn(async move {
                if let Ok(error) = failed.await {
                    let _ = exit_tx.send(fail(error));
                }
            });
            Reply::FeedThenExit(feed, exit_rx)
        }
        Err(error) => Reply::Exit(fail(error)),
    }
}

pub async fn dispatch(state: &SharedState, session: &Session, tag: &str, payload: Value) -> Reply {
    if let Some(reply) = crate::device::rpc::dispatch(state, session, tag, &payload).await {
        return reply;
    }
    if let Some(reply) = crate::workspace::dispatch(state, session, tag, &payload).await {
        return reply;
    }
    if let Some(reply) = crate::host::dispatch(state, session, tag, &payload).await {
        return reply;
    }
    if let Some(reply) = crate::vcs::dispatch(state, session, tag, &payload).await {
        return reply;
    }
    if let Some(reply) = crate::terminal::dispatch(state, session, tag, &payload).await {
        return reply;
    }
    if let Some(reply) = crate::forge::dispatch(state, session, tag, &payload).await {
        return reply;
    }
    if let Some(reply) = crate::scheduled_tasks::rpc::dispatch(state, session, tag, &payload).await
    {
        return reply;
    }
    if let Some(reply) = crate::workflows::dispatch(state, session, tag, &payload).await {
        return reply;
    }
    if let Some(reply) = crate::peer::rpc::dispatch(state, session, tag, &payload).await {
        return reply;
    }
    let Some((scope, _kind)) = method(tag) else {
        eprintln!("rpc: {tag} is not implemented by this server");
        return Reply::Exit(die(format!("Unknown request tag: {tag}")));
    };
    if let Some(missing) = std::iter::once(scope)
        .chain(payload_scopes(tag, &payload).iter().copied())
        .find(|scope| !session.has_scope(scope))
    {
        return Reply::Exit(fail(authorization_error(missing)));
    }
    match tag {
        "server.probe" => success(json!({"serverTime": crate::time::now_iso()})),
        "server.getConfig" => {
            let mut config = {
                let found = state.discovery.for_config().await;
                server_config::build_config(&state.config_inputs(session, found), false)
            };
            if let Some(providers) = config["providers"].as_array_mut() {
                let status = &state.orchestrator.providers.status;
                status.attach_workspaces(providers);
            }
            success(config)
        }
        "server.updateProvider" => {
            let providers = state.orchestrator.providers.clone();
            match crate::provider::maintenance_runner::update_provider(providers, &payload).await {
                Ok(value) => success(value),
                Err(error) => Reply::Exit(fail(error)),
            }
        }
        "server.searchAcpRegistry" => {
            let caches = state.orchestrator.engine.config.caches_dir();
            match crate::provider::acp_registry::search(&caches, &payload).await {
                Ok(value) => success(value),
                Err(error) => Reply::Exit(fail(error)),
            }
        }
        "server.prepareAcpRegistryAgent" => {
            let agent_id = payload["agentId"].as_str().unwrap_or_default().trim();
            if !crate::provider::acp_registry::matches_id(agent_id) {
                return Reply::Exit(die(
                    "Expected a string matching the RegExp ^[a-z0-9][a-z0-9._-]*$\n  at [\"agentId\"]",
                ));
            }
            if let Some(blocked) = crate::host::managed_policy::disallowed_driver("acpRegistry") {
                return Reply::Exit(fail(json!({
                    "_tag": "AcpRegistryOperationError",
                    "reason": "install_failed",
                    "message": blocked,
                })));
            }
            let config = &state.orchestrator.engine.config;
            match crate::provider::acp_registry_install::prepare(
                &config.base_dir,
                &config.caches_dir(),
                &payload,
            )
            .await
            {
                Ok(value) => success(value),
                Err(error) => Reply::Exit(fail(error)),
            }
        }
        "server.uninstallAcpRegistryManagedBinary" => {
            let agent_id = payload["agentId"].as_str().unwrap_or_default().trim();
            if !crate::provider::acp_registry::matches_id(agent_id) {
                return Reply::Exit(die(
                    "Expected a string matching the RegExp ^[a-z0-9][a-z0-9._-]*$\n  at [\"agentId\"]",
                ));
            }
            let config = &state.orchestrator.engine.config;
            let settings = server_config::read_settings(&config.settings_path());
            match crate::provider::acp_registry::uninstall_managed_binary(
                &config.base_dir,
                &settings,
                &payload,
            ) {
                Ok(value) => success(value),
                Err(error) => Reply::Exit(fail(error)),
            }
        }
        "server.importAcpRegistrySession" => {
            let input = match crate::provider::acp_import::decode(&payload) {
                Ok(input) => input,
                Err(issue) => return Reply::Exit(die(issue)),
            };
            match crate::provider::acp_import::import(&state.orchestrator, &input).await {
                Ok(value) => success(value),
                Err(error) => Reply::Exit(fail(error)),
            }
        }
        "server.listAcpRegistrySessions"
        | "server.deleteAcpRegistrySession"
        | "server.listAcpRegistryProviders"
        | "server.setAcpRegistryProvider"
        | "server.disableAcpRegistryProvider"
        | "server.logoutAcpRegistry"
        | "server.acceptAcpRegistryUrlAuth" => {
            let providers = state.orchestrator.providers.clone();
            match crate::provider::acp_registry_manage::handle(&providers, tag, &payload).await {
                Ok(value) => success(value),
                Err(error) => Reply::Exit(fail(error)),
            }
        }
        "provider.install.subscribe" => {
            let providers = &state.orchestrator.providers;
            match crate::provider::setup::install_subscribe(providers, &payload).await {
                Ok(feed) => Reply::Feed(feed),
                Err(error) => Reply::Exit(fail(error)),
            }
        }
        "provider.install.start" | "provider.install.cancel" | "provider.install.remove" => {
            let providers = &state.orchestrator.providers;
            match crate::provider::setup::install(providers, tag, &payload).await {
                Ok(value) => success(value),
                Err(error) => Reply::Exit(fail(error)),
            }
        }
        "provider.auth.subscribe" => sign_in_feed(crate::provider::auth::subscribe(
            &state.orchestrator.providers,
            &payload,
            &session.session_id,
            state.host.settings.subscribe(),
        )),
        "provider.chatgpt.handoff.subscribe"
            if !payload["profile"].is_null()
                && !crate::provider::auth::is_client_id(&payload["profile"]["clientId"]) =>
        {
            Reply::Exit(die(
                "Expected a string matching the RegExp ^oaiapp_[\\w-]+$\n  at [\"profile\"][\"clientId\"]",
            ))
        }
        "provider.chatgpt.handoff.subscribe" => sign_in_feed(crate::provider::auth::hand_off(
            &payload,
            &session.session_id,
        )),
        "provider.chatgpt.reconnect-profile" => {
            match crate::provider::auth::reconnect_profile(&state.orchestrator.providers, &payload)
            {
                Ok(value) => success(value),
                Err(error) => Reply::Exit(fail(error)),
            }
        }
        "provider.chatgpt.import-profile" => {
            let providers = &state.orchestrator.providers;
            match crate::provider::auth::import_profile(providers, &payload).await {
                Ok(value) => success(value),
                Err(error) => Reply::Exit(fail(error)),
            }
        }
        "provider.auth.start"
        | "provider.auth.respond"
        | "provider.auth.complete"
        | "provider.auth.cancel"
        | "provider.auth.removeMethod"
        | "provider.auth.logout" => {
            match crate::provider::auth::handle(
                &state.orchestrator.providers,
                tag,
                &payload,
                &session.session_id,
            )
            .await
            {
                Ok(value) => success(value),
                Err(error) => Reply::Exit(fail(error)),
            }
        }
        "server.refreshProviders" => {
            match crate::provider::workspace_snapshots::refresh_providers(state, &payload).await {
                Ok(providers) => success(json!({"providers": providers})),
                Err(error) => Reply::Exit(fail(error)),
            }
        }
        "orchestration.subscribeShell" => {
            let Some(options) = shell_stream::Options::decode(&payload) else {
                return Reply::Exit(die(
                    "Expected a value greater than or equal to 0\n  at [\"afterSequence\"]",
                ));
            };
            match shell_stream::open(state.orchestrator.engine.clone(), options).await {
                Ok(shell_stream::Opened::Live(items, live)) => Reply::Live(items, live),
                Ok(shell_stream::Opened::SnapshotRequired(item)) => {
                    let (tx, rx) = tokio::sync::mpsc::channel(1);
                    let _ = tx.try_send(vec![item]);
                    Reply::Feed(rx)
                }
                Err(error) => Reply::Exit(fail(snapshot_error(format!(
                    "Failed to load the orchestration shell: {error}"
                )))),
            }
        }
        "orchestration.dispatchCommand" => dispatch_command(state, payload).await,
        "orchestration.launchThread" => launch_thread(state, payload).await,
        "orchestration.forceStopThread" => force_stop_thread(state, &payload).await,
        "orchestration.stopWorkflow" => stop_workflow(state, &payload).await,
        "projects.mutate" => mutate_project(state, payload).await,
        "orchestration.getArchivedShellSnapshot" => {
            match state.read(shell::read_archived_shell_snapshot).await {
                Ok(mut snapshot) => {
                    crate::forge::enrichment::enrich(&mut snapshot["projects"]);
                    success(shell_wire::encode_container(
                        snapshot,
                        Compact::of(&payload),
                        &["projects", "threads"],
                    ))
                }
                Err(error) => Reply::Exit(fail(snapshot_error(error))),
            }
        }
        "orchestration.getThreadFamily" => {
            let Some(thread_id) = payload["threadId"]
                .as_str()
                .map(str::trim)
                .filter(|id| !id.is_empty())
                .map(str::to_owned)
            else {
                return Reply::Exit(die("Expected { readonly threadId: ThreadId }"));
            };
            let compact = Compact::of(&payload);
            shell_rows(
                state,
                "Failed to load the thread family",
                move |connection| {
                    let family = shell_trim::read_thread_family(connection, &thread_id)?;
                    Ok(shell_wire::encode_container(family, compact, &["threads"]))
                },
            )
            .await
        }
        "orchestration.getOlderSettledThreads" => {
            let Some(request) = shell_trim::OlderSettled::decode(&payload) else {
                return Reply::Exit(die(
                    "Expected { readonly before: { readonly settledAt: string; readonly threadId?: ThreadId }; readonly projectIds?: ReadonlyArray<ProjectId>; readonly limit: number }",
                ));
            };
            let compact = Compact::of(&payload);
            shell_rows(
                state,
                "Failed to load older settled threads",
                move |connection| {
                    let page = shell_trim::read_older_settled(connection, &request)?;
                    Ok(shell_wire::encode_container(
                        page,
                        compact,
                        &["threads", "counts"],
                    ))
                },
            )
            .await
        }
        "orchestration.getThreadTitles" | "orchestration.getThreadLinkMetadata" => {
            let Some(ids) = payload["threadIds"]
                .as_array()
                .filter(|ids| ids.iter().all(Value::is_string))
                .map(|ids| json!(ids).to_string())
            else {
                return Reply::Exit(die(
                    "Expected { readonly threadIds: ReadonlyArray<ThreadId> }",
                ));
            };
            let titles = tag == "orchestration.getThreadTitles";
            let failure = if titles {
                "Failed to load thread titles"
            } else {
                "Failed to load thread link metadata"
            };
            shell_rows(state, failure, move |connection| {
                shell::read_thread_names(connection, &ids, !titles)
            })
            .await
        }
        "orchestration.getWorktreeThreadIds" => {
            let Some(path) = payload["worktreePath"]
                .as_str()
                .map(str::trim)
                .filter(|path| !path.is_empty())
                .map(str::to_owned)
            else {
                return Reply::Exit(die("Expected { readonly worktreePath: string }"));
            };
            shell_rows(
                state,
                "Failed to load the worktree's threads",
                move |connection| {
                    crate::workspace::known::worktree_threads(connection, &path)
                        .map(|ids| json!({"threadIds": ids}))
                },
            )
            .await
        }
        "orchestration.subscribeThread" => subscribe_thread(state, payload).await,
        "orchestration.getThreadProjection" => get_thread_projection(state, payload).await,
        "orchestration.getTurnItem" => get_turn_item(state, &payload).await,
        "orchestration.subscribePromptSuggestion" => {
            let Some(thread_id) = payload
                .get("threadId")
                .and_then(Value::as_str)
                .filter(|id| !id.trim().is_empty())
            else {
                return Reply::Exit(die("Expected { readonly threadId: ThreadId }"));
            };
            let providers = &state.orchestrator.providers;
            let (first, changes) = providers
                .suggestions
                .subscribe(providers.engine().clone(), thread_id.to_owned())
                .await;
            Reply::Live(vec![first], changes)
        }
        "orchestration.subscribeCommandOutput" => {
            let field = |key: &str| {
                payload
                    .get(key)
                    .and_then(Value::as_str)
                    .filter(|id| !id.trim().is_empty())
                    .map(str::to_owned)
            };
            let (Some(thread_id), Some(item_id)) = (field("threadId"), field("itemId")) else {
                return Reply::Exit(die(
                    "Expected { readonly threadId: ThreadId; readonly itemId: TurnItemId }",
                ));
            };
            let providers = &state.orchestrator.providers;
            let (frames, exit) =
                providers
                    .command_output
                    .subscribe(providers.engine().clone(), thread_id, item_id);
            Reply::FeedThenExit(frames, exit)
        }
        "orchestration.getTurnDiff" | "orchestration.getFullThreadDiff" => {
            turn_diff(state, tag, &payload).await
        }
        "orchestration.searchThreads" => search_threads(state, payload).await,
        "orchestration.searchThread" => {
            crate::orchestration::find::search(state, &payload, false).await
        }
        "orchestration.searchThreadStream" => {
            crate::orchestration::find::search(state, &payload, true).await
        }
        "orchestration.getWorkflowScript" => workflow_script(&payload).await,
        "orchestration.getNativeChildWork" => native_child_work(state, &payload).await,
        "mcpApps.callTool"
        | "mcpApps.toolInfo"
        | "mcpApps.readResource"
        | "mcpApps.updateModelContext" => {
            crate::orchestration::mcp_apps::call(state, tag, &payload).await
        }
        _ => Reply::Exit(die(format!("Unknown request tag: {tag}"))),
    }
}

/// A read of shell rows, failing with `OrchestrationV2GetShellSnapshotError`.
async fn shell_rows(
    state: &SharedState,
    failure: &str,
    read: impl FnOnce(&rusqlite::Connection) -> rusqlite::Result<Value> + Send + 'static,
) -> Reply {
    match state.read(read).await {
        Ok(value) => success(value),
        Err(error) => Reply::Exit(fail(snapshot_error(format!("{failure}: {error}")))),
    }
}

/// `OrchestrationV2SearchThreadsInput`: the decoded request, or the schema failure.
struct SearchRequest {
    query: String,
    limit: Option<usize>,
    older_settled_before: Option<String>,
    project_ids: Option<Vec<String>>,
    environment_label: Option<String>,
    titles_only: bool,
}

fn decode_search_request(payload: &Value) -> Result<SearchRequest, String> {
    use crate::orchestration::search::js;
    let expected = "Expected { readonly query: string; readonly limit?: number; readonly olderSettledBefore?: string; readonly projectIds?: ReadonlyArray<string>; readonly environmentLabel?: string; readonly titlesOnly?: boolean }";
    let Some(object) = payload.as_object() else {
        return Err(expected.to_owned());
    };
    let at = |message: &str, path: &str| format!("{message}\n  at {path}");
    let query = match object.get("query") {
        None => return Err(at("Missing key", "[\"query\"]")),
        Some(Value::String(query)) => query,
        Some(_) => return Err(at("Expected string", "[\"query\"]")),
    };
    let query = js::string(js::trim(&js::u16s(query)));
    let length = query.encode_utf16().count();
    if length < 2 {
        return Err(at(
            "Expected a value with a length of at least 2",
            "[\"query\"]",
        ));
    }
    if length > 200 {
        return Err(at(
            "Expected a value with a length of at most 200",
            "[\"query\"]",
        ));
    }
    let limit = match object.get("limit") {
        None => None,
        Some(value) => match value.as_f64() {
            None => return Err(at("Expected number", "[\"limit\"]")),
            Some(number) if number.fract() != 0.0 => {
                return Err(at("Expected an integer", "[\"limit\"]"));
            }
            Some(number) if !(1.0..=50.0).contains(&number) => {
                return Err(at("Expected a value between 1 and 50", "[\"limit\"]"));
            }
            #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
            Some(number) => Some(number as usize),
        },
    };
    let string_key = |key: &str| match object.get(key) {
        None => Ok(None),
        Some(Value::String(text)) => Ok(Some(text.clone())),
        Some(_) => Err(at("Expected string", &format!("[\"{key}\"]"))),
    };
    let older_settled_before = string_key("olderSettledBefore")?;
    let project_ids = match object.get("projectIds") {
        None => None,
        Some(Value::Array(ids)) => {
            let mut out = Vec::with_capacity(ids.len());
            for (index, id) in ids.iter().enumerate() {
                let path = format!("[\"projectIds\"][{index}]");
                match id.as_str() {
                    None => return Err(at("Expected string", &path)),
                    Some(id) if id.trim().is_empty() => {
                        return Err(at("Expected a non-blank string", &path));
                    }
                    Some(id) => out.push(id.trim().to_owned()),
                }
            }
            Some(out)
        }
        Some(_) => return Err(at("Expected array", "[\"projectIds\"]")),
    };
    let environment_label = string_key("environmentLabel")?;
    let titles_only = match object.get("titlesOnly") {
        None => false,
        Some(Value::Bool(flag)) => *flag,
        Some(_) => return Err(at("Expected boolean", "[\"titlesOnly\"]")),
    };
    Ok(SearchRequest {
        query,
        limit,
        older_settled_before,
        project_ids,
        environment_label,
        titles_only,
    })
}

/// `orchestration.getWorkflowScript` (`workflowScriptQuery.ts`).
async fn workflow_script(payload: &Value) -> Reply {
    let id = trimmed(usize::MAX);
    let input = object(
        payload,
        "object",
        &[("threadId", Required, &id), ("scriptPath", Required, &id)],
    );
    let path = match input {
        Ok(input) => input["scriptPath"].as_str().unwrap_or_default().to_owned(),
        Err(message) => return Reply::Exit(die(message)),
    };
    let read = move || crate::orchestration::workflow_script::read(&path);
    match tokio::task::spawn_blocking(read).await {
        Ok(Ok(value)) => success(value),
        Ok(Err(error)) => Reply::Exit(fail(error)),
        Err(error) => Reply::Exit(die(error.to_string())),
    }
}

/// `orchestration.getNativeChildWork` (`NativeChildWorkQuery.ts`).
async fn native_child_work(state: &SharedState, payload: &Value) -> Reply {
    use crate::orchestration::native_child_work::{ReadError, read};
    let input = object(
        payload,
        "object",
        &[("threadId", Required, &trimmed(usize::MAX))],
    );
    let thread_id = match input {
        Ok(input) => input["threadId"].as_str().unwrap_or_default().to_owned(),
        Err(message) => return Reply::Exit(die(message)),
    };
    let state_dir = state.config.state_dir.clone();
    let id = thread_id.clone();
    let result = state
        .read(move |connection| Ok(read(connection, &state_dir, &id)))
        .await
        .unwrap_or_else(|error| Err(error.into()));
    match result {
        Ok(value) => success(value),
        Err(error) => {
            let (name, message) = match error {
                ReadError::NotFound => (
                    "ProjectionStoreThreadNotFoundError",
                    format!("No orchestration projection exists for thread {thread_id}."),
                ),
                ReadError::Database(message) => ("ProjectionStoreReadError", message),
            };
            let cause = json!({
                "name": "OrchestratorProjectionError",
                "message": format!("Failed to load orchestration projection for thread {thread_id}."),
                "cause": {"name": name, "message": message},
            });
            Reply::Exit(fail(json!({
                "_tag": "OrchestrationV2GetNativeChildWorkError",
                "threadId": thread_id,
                "cause": cause,
            })))
        }
    }
}

/// `orchestration.searchThreads` (`searchThreadsWithOlderSettledRows`).
async fn search_threads(state: &SharedState, payload: Value) -> Reply {
    use crate::orchestration::search;
    let request = match decode_search_request(&payload) {
        Ok(request) => request,
        Err(message) => return Reply::Exit(die(message)),
    };
    let result = state
        .read(move |connection| {
            let matches = if request.titles_only {
                Vec::new()
            } else {
                search::search_rpc_messages(
                    connection,
                    &request.query,
                    request.limit.unwrap_or(50),
                    request.project_ids.clone(),
                )?
            };
            let mut result = json!({
                "matches": matches.iter().map(search::MessageHit::to_json).collect::<Vec<_>>(),
            });
            if let Some(before) = &request.older_settled_before {
                let message_ids: Vec<String> =
                    matches.iter().map(|hit| hit.thread_id.clone()).collect();
                let ids = search::search_older_settled(
                    connection,
                    &request.query,
                    before,
                    request.project_ids.as_deref(),
                    request.environment_label.as_deref(),
                    &message_ids,
                )?;
                let threads = shell::read_active_thread_shells(connection, &ids)?;
                let mut threads = threads;
                threads.sort_by_key(|thread| {
                    ids.iter()
                        .position(|id| thread["id"].as_str() == Some(id.as_str()))
                        .unwrap_or(usize::MAX)
                });
                result["snapshotSequence"] = json!(shell::latest_application_sequence(connection)?);
                result["threads"] = json!(threads);
            }
            Ok(result)
        })
        .await;
    match result {
        Ok(value) => success(value),
        Err(error) => Reply::Exit(fail(json!({
            "_tag": "OrchestrationSearchThreadsError",
            "message": "Failed to search threads",
            "cause": {"_tag": "ThreadSearchError", "operation": "query", "message": "Thread search query failed.", "detail": error.to_string()},
        }))),
    }
}

/// `orchestration.forceStopThread` (`ThreadManagementService.forceStopThread`).
async fn force_stop_thread(state: &SharedState, payload: &Value) -> Reply {
    use crate::orchestration::force_stop::{ForceStopError, force_stop};
    let blank = |key: &str| {
        Reply::Exit(die(format!(
            "Expected a non-blank string\n  at [\"{key}\"]"
        )))
    };
    let Some(thread_id) = payload.get("threadId").and_then(Value::as_str) else {
        return Reply::Exit(die(
            "Expected { readonly threadId: ThreadId; readonly runId?: RunId }",
        ));
    };
    if thread_id.trim().is_empty() {
        return blank("threadId");
    }
    let run_id = payload.get("runId");
    if let Some(run_id) = run_id {
        match run_id.as_str() {
            Some(id) if id.trim().is_empty() => return blank("runId"),
            Some(_) => {}
            None => {
                return Reply::Exit(die(
                    "Expected { readonly threadId: ThreadId; readonly runId?: RunId }",
                ));
            }
        }
    }
    match force_stop(
        &state.orchestrator,
        thread_id,
        run_id.and_then(Value::as_str),
    )
    .await
    {
        Ok(result) => success(result),
        Err(error) => {
            let mut body = json!({
                "_tag": "OrchestrationV2ForceStopThreadError",
                "threadId": thread_id,
            });
            match error {
                ForceStopError::Superseded => body["reason"] = json!("superseded"),
                ForceStopError::NotFound => {
                    body["cause"] = json!({
                        "name": "OrchestratorProjectionError",
                        "message": format!(
                            "Failed to load orchestration projection for thread {thread_id}."
                        ),
                        "cause": {
                            "name": "ProjectionStoreThreadNotFoundError",
                            "message": format!(
                                "No orchestration projection exists for thread {thread_id}."
                            ),
                        },
                    });
                }
                ForceStopError::Failed => {}
            }
            Reply::Exit(fail(body))
        }
    }
}

/// `orchestration.stopWorkflow` (`ThreadManagementService.stopWorkflow`).
async fn stop_workflow(state: &SharedState, payload: &Value) -> Reply {
    let field = |key: &str| payload.get(key).and_then(Value::as_str);
    let (Some(thread_id), Some(subagent_id)) = (field("threadId"), field("subagentId")) else {
        return Reply::Exit(die(
            "Expected { readonly threadId: ThreadId; readonly subagentId: NodeId }",
        ));
    };
    for (key, value) in [("threadId", thread_id), ("subagentId", subagent_id)] {
        if value.trim().is_empty() {
            return Reply::Exit(die(format!(
                "Expected a non-blank string\n  at [\"{key}\"]"
            )));
        }
    }
    match crate::orchestration::force_stop::stop_workflow(
        &state.orchestrator,
        thread_id,
        subagent_id,
    )
    .await
    {
        Ok(()) => success(Value::Null),
        Err(error) => Reply::Exit(fail(json!({
            "_tag": "OrchestrationV2StopWorkflowError",
            "threadId": thread_id,
            "subagentId": subagent_id,
            "reason": error.reason(),
        }))),
    }
}

/// `orchestration.getTurnDiff` / `getFullThreadDiff` (`CheckpointDiffQuery`).
async fn turn_diff(state: &SharedState, tag: &str, payload: &Value) -> Reply {
    use crate::orchestration::checkpoints;
    let full = tag == "orchestration.getFullThreadDiff";
    let count = |key: &str| payload.get(key).and_then(Value::as_i64).filter(|n| *n >= 0);
    let thread_id = payload
        .get("threadId")
        .and_then(Value::as_str)
        .filter(|id| !id.trim().is_empty());
    let from = if full {
        Some(0)
    } else {
        count("fromTurnCount")
    };
    let (Some(thread_id), Some(from), Some(to)) = (thread_id, from, count("toTurnCount")) else {
        return Reply::Exit(die(format!("Invalid {tag} payload")));
    };
    if from > to {
        return Reply::Exit(die(
            "fromTurnCount must be less than or equal to toTurnCount",
        ));
    }
    let ignore_whitespace = payload
        .get("ignoreWhitespace")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let engine = &state.orchestrator.engine;
    let result = if full {
        checkpoints::get_full_thread_diff(engine, thread_id, to, ignore_whitespace).await
    } else {
        checkpoints::get_turn_diff(
            engine,
            "CheckpointDiffQuery.getTurnDiff",
            thread_id,
            from,
            to,
            ignore_whitespace,
        )
        .await
    };
    match result {
        Ok(diff) => success(diff),
        Err(error) => Reply::Exit(fail(if full {
            json!({
                "_tag": "OrchestrationGetFullThreadDiffError",
                "message": "Failed to load full thread diff",
                "cause": error.defect(),
            })
        } else {
            json!({
                "_tag": "OrchestrationGetTurnDiffError",
                "message": "Failed to load turn diff",
                "cause": error.defect(),
            })
        })),
    }
}

async fn subscribe_thread(state: &SharedState, payload: Value) -> Reply {
    let Some(thread_id) = payload
        .get("threadId")
        .and_then(Value::as_str)
        .map(str::to_owned)
        .filter(|id| !id.trim().is_empty())
    else {
        return Reply::Exit(die(
            "Expected { readonly threadId: ThreadId, ... }, got a payload without a threadId",
        ));
    };
    let options = thread_stream::Options::of(&payload);
    let engine = &state.orchestrator.engine;
    if let Err(error) = engine.ensure_transcript(&thread_id).await {
        return thread_read_failure(&thread_id, &error.into());
    }
    let read_id = thread_id.clone();
    let published = engine.subscribe();
    let result = engine
        .read_thread(&thread_id, move |connection| {
            read_opening(connection, &read_id, options)
        })
        .await;
    match result {
        Ok(opening) => {
            let (values, live) = thread_stream::stream(opening, published, thread_id, options);
            Reply::Live(values, live)
        }
        Err(error) => thread_read_failure(&thread_id, &error),
    }
}

fn thread_read_failure(thread_id: &str, error: &ThreadReadError) -> Reply {
    let cause = match error {
        ThreadReadError::NotFound(_) => json!({
            "name": "OrchestratorProjectionError",
            "message": format!("Failed to load orchestration projection for thread {thread_id}."),
            "cause": {"name": "ProjectionStoreThreadNotFoundError", "message": error.to_string()},
        }),
        ThreadReadError::Sqlite(_) => {
            json!({"name": "OrchestratorProjectionError", "message": error.to_string()})
        }
    };
    Reply::Exit(fail(json!({
        "_tag": "OrchestrationV2GetThreadProjectionError",
        "threadId": thread_id,
        "message": format!("Failed to load orchestration V2 thread {thread_id}"),
        "cause": cause,
    })))
}

/// `orchestration.getThreadProjection`, failing like T3 for a missing or deleted thread.
async fn get_thread_projection(state: &SharedState, payload: Value) -> Reply {
    let Some(thread_id) = payload
        .get("threadId")
        .and_then(Value::as_str)
        .map(str::to_owned)
        .filter(|id| !id.trim().is_empty())
    else {
        return Reply::Exit(die(
            "Expected { readonly threadId: ThreadId, ... }, got a payload without a threadId",
        ));
    };
    let read_id = thread_id.clone();
    let engine = &state.orchestrator.engine;
    let result = engine
        .read_thread(&thread_id, move |connection| {
            read_thread_projection_slice(connection, &payload, &read_id)
        })
        .await;
    match result {
        Ok(projection) => success(projection),
        Err(error) => thread_read_failure(&thread_id, &error),
    }
}

/// `orchestration.getTurnItem`: one item in full, for a row the reader opens.
async fn get_turn_item(state: &SharedState, payload: &Value) -> Reply {
    let field = |key: &str| non_blank(payload, key).map(|id| id.trim().to_owned());
    let (thread_id, item_id) = match (field("threadId"), field("itemId")) {
        (Ok(thread_id), Ok(item_id)) => (thread_id, item_id),
        (Err(reply), _) | (_, Err(reply)) => return reply,
    };
    let read_id = thread_id.clone();
    let engine = &state.orchestrator.engine;
    let item = engine
        .read_thread(&thread_id, move |connection| {
            Ok(crate::orchestration::thread::read_turn_item(
                connection, &read_id, &item_id,
            )?)
        })
        .await;
    match item {
        Ok(item) => success(item),
        Err(error) => Reply::Exit(fail(json!({
            "_tag": "OrchestrationV2GetThreadProjectionError",
            "threadId": thread_id,
            "message": "Failed to load turn item",
            "cause": {"name": "OrchestratorProjectionError", "message": error.to_string()},
        }))),
    }
}

fn dispatch_error(command: &Value, error: &CommitError) -> Value {
    let command_id = command.get("commandId").cloned().unwrap_or(Value::Null);
    let command_type = command.get("type").cloned().unwrap_or(Value::Null);
    // Most commands load their thread's projection first (`loadProjectionForCommand`), so a
    // missing thread fails as that read, not as a dispatch refusal.
    if let CommitError::Refused(refusal) = error
        && let Some(thread_id) = command.get("threadId").and_then(Value::as_str)
        && refusal.0 == format!("Thread {thread_id} was not found.")
    {
        let missing = format!("No orchestration projection exists for thread {thread_id}.");
        return json!({
            "_tag": "OrchestrationV2DispatchCommandError",
            "commandId": command_id,
            "commandType": command_type,
            "message": missing,
            "detail": missing,
            "cause": {
                "name": "OrchestratorProjectionError",
                "message": format!("Failed to load orchestration projection for thread {thread_id}."),
                "cause": {"name": "ProjectionStoreThreadNotFoundError", "message": missing},
            },
        });
    }
    let mut wire = json!({
        "_tag": "OrchestrationV2DispatchCommandError",
        "commandId": command_id,
        "commandType": command_type,
        "message": match error {
            CommitError::Refused(refusal) => refusal.0.clone(),
            CommitError::Storage(_) | CommitError::Invalid(_) => {
                "Failed to dispatch orchestration V2 command".to_owned()
            }
        },
        "detail": error.to_string(),
    });
    // The orchestrator's refusal travels as the cause, as T3's `OrchestratorDispatchError`.
    if let CommitError::Refused(refusal) = error
        && refusal
            .0
            .ends_with("Wait for it to finish, then retry the provider selection change.")
    {
        // Node raises this one as its own tagged error, not a dispatch failure.
        wire["cause"] = json!({
            "message": refusal.0,
            "name": "OrchestratorProviderSelectionBusyError",
        });
    } else if let CommitError::Refused(refusal) = error
        && refusal.0 == crate::orchestration::pr_watch::SUBAGENT_READ_ONLY
    {
        wire["cause"] = json!({
            "message": refusal.0,
            "name": "OrchestratorSubagentThreadReadOnlyError",
        });
    } else if let CommitError::Refused(refusal) = error
        && crate::host::managed_policy::is_ceiling_refusal(&refusal.0)
    {
        // Node raises the ceiling as its own tagged error, not a dispatch failure.
        wire["cause"] = json!({
            "name": "OrchestratorRuntimeModeAboveCeilingError",
            "message": refusal.0,
        });
    } else if let CommitError::Refused(refusal) = error
        && crate::orchestration::thread_move::is_moved_refusal(&refusal.0)
    {
        wire["cause"] = json!({"name": "OrchestratorThreadMovedError", "message": refusal.0});
    } else if let CommitError::Refused(refusal) = error
        && let Some(thread_id) = refusal
            .0
            .strip_prefix("No orchestration projection exists for thread ")
            .and_then(|rest| rest.strip_suffix('.'))
    {
        // The thread read failed before any decision: T3's `OrchestratorProjectionError`.
        wire["cause"] = json!({
            "name": "OrchestratorProjectionError",
            "message": format!("Failed to load orchestration projection for thread {thread_id}."),
            "cause": {"name": "ProjectionStoreThreadNotFoundError", "message": refusal.0},
        });
    } else if let CommitError::Refused(refusal) = error
        && let Some(cause) =
            provider_gate::refusal_cause(&refusal.0, command_id.as_str().unwrap_or_default())
    {
        wire["cause"] = cause;
    } else if let CommitError::Refused(refusal) = error
        && command_type == "queued-run.edit"
    {
        // A refused edit is reported as rejected, so clients drop it instead of retrying.
        wire["cause"] = json!({
            "cause": refusal.0,
            "message": format!(
                "Orchestration command queued-run.edit ({}) was rejected before commit.",
                command_id.as_str().unwrap_or_default()
            ),
            "name": "OrchestratorCommandRejectedError",
        });
    } else if let CommitError::Refused(refusal) = error {
        wire["cause"] = json!({
            "cause": refusal.0,
            "message": format!(
                "Failed to dispatch orchestration command {} ({}).",
                command_type.as_str().unwrap_or_default(),
                command_id.as_str().unwrap_or_default()
            ),
            "name": "OrchestratorDispatchError",
        });
    }
    wire
}

/// `ThreadManagementService.withCreationProvenance` as `ws.ts` applies it to a client's command:
/// the user created it, from the client's `creationSource` or "web". Only the server stamps a
/// link's origin or folds in a first message, so a client's `thread.create` loses those.
fn with_creation_provenance(payload: &mut Value) {
    let kind = payload["type"].as_str().unwrap_or_default().to_owned();
    if !matches!(
        kind.as_str(),
        "thread.create"
            | "message.dispatch"
            | "runtime-request.respond"
            | "thread.fork"
            | "thread.merge_back"
            | "delegated_task.request"
    ) {
        return;
    }
    let Some(command) = payload.as_object_mut() else {
        return;
    };
    if kind == "thread.create" {
        for field in [
            "linkOrigin",
            "delegatedFrom",
            "initialMessage",
            "workflowRun",
        ] {
            command.remove(field);
        }
    }
    let source = command
        .get("creationSource")
        .filter(|source| !source.is_null())
        .cloned()
        .unwrap_or_else(|| json!("web"));
    command.insert("createdBy".to_owned(), json!("user"));
    command.insert("creationSource".to_owned(), source);
}

/// The two commands clients send from a pull request's address, decoded whole: a number or name
/// that is not one would otherwise be stored on the thread.
fn decode_link_command(payload: Value) -> Result<Value, String> {
    let kind = match payload["type"].as_str() {
        Some("thread.pull-request.link") => literal(&["thread.pull-request.link"]),
        Some("thread.pull-request.unlink") => literal(&["thread.pull-request.unlink"]),
        _ => return Ok(payload),
    };
    let source = literal(&["manual", "created", "agent", "stack", "stack-dismissed"]);
    let name = trimmed(usize::MAX);
    let mut fields: Vec<Field<'_>> = vec![
        ("type", Required, &kind),
        ("commandId", Required, &name),
        ("threadId", Required, &name),
        ("host", Required, &name),
        ("repository", Required, &name),
        ("number", Required, &positive),
    ];
    if payload["type"] == "thread.pull-request.link" {
        fields.push(("url", Required, &name));
        fields.push(("source", Required, &source));
        fields.push(("repositoryWebUrl", Optional, &name));
    }
    object(&payload, "OrchestrationV2Command", &fields)
}

async fn dispatch_command(state: &SharedState, payload: Value) -> Reply {
    let mut payload = match decode_link_command(payload) {
        Ok(payload) => payload,
        Err(issue) => return Reply::Exit(die(issue)),
    };
    with_creation_provenance(&mut payload);
    let claimed = match crate::host::assets::claim::prepare_command(state, &mut payload).await {
        Ok(claimed) => claimed,
        Err(error) => return Reply::Exit(fail(claim_dispatch_error(&payload, &error))),
    };
    let dispatched = state.orchestrator.dispatch_json(payload.clone()).await;
    match &dispatched {
        Ok(_) => crate::host::assets::claim::settle_accepted(state, &payload, claimed).await,
        Err(CommitError::Refused(_)) => crate::host::assets::claim::release(&claimed),
        Err(_) => {}
    }
    match dispatched {
        Ok(sequence) => {
            if payload["type"] == "prepared-run.retry" {
                // `retryPreparation` then `prepareRun`: the run prepares again under the retry's id.
                let orchestrator = state.orchestrator.clone();
                let thread = payload["threadId"].as_str().unwrap_or_default().to_owned();
                let command = payload["commandId"].as_str().unwrap_or_default().to_owned();
                tokio::spawn(
                    async move { orchestrator.prepare_workspace(&thread, &command).await },
                );
            }
            success(json!({"sequence": sequence}))
        }
        Err(CommitError::Invalid(issue)) => Reply::Exit(die(issue)),
        Err(error) => Reply::Exit(fail(dispatch_error(&payload, &error))),
    }
}

async fn launch_thread(state: &SharedState, mut payload: Value) -> Reply {
    // Only the server stamps where work came from, so a client's launch cannot claim it.
    if let Some(fields) = payload.as_object_mut() {
        for field in ["linkOrigin", "delegatedFrom", "workflowRun"] {
            fields.remove(field);
        }
    }
    let mut launch =
        match serde_json::from_value::<t3_protocol::commands::ThreadLaunch>(payload.clone()) {
            Ok(launch) => launch,
            Err(error) => {
                return Reply::Exit(die(format!(
                    "Expected OrchestrationV2ThreadLaunchInput, got an undecodable payload: {error}"
                )));
            }
        };
    // Only an agent's launch carries these; the client input schema has none of them.
    launch.extra.remove("createdBy");
    launch.extra.remove("titleRenamed");
    launch.extra.remove("workflowRun");
    launch.extra.remove("importedNativeThread");
    if let Some(message) = launch.initial_message.as_mut() {
        message.extra.remove("senderThreadId");
    }
    let claimed = match claim_launch_attachments(state, &mut launch).await {
        Ok(claimed) => claimed,
        Err(error) => {
            return Reply::Exit(fail(json!({
                "_tag": "OrchestrationV2ThreadLaunchError",
                "commandId": payload.get("commandId").cloned().unwrap_or(Value::Null),
                "projectId": payload.get("projectId").cloned().unwrap_or(Value::Null),
                "message": error.0,
                "cause": {"message": error.0, "name": "AttachmentClaimError"},
            })));
        }
    };
    let claimed_message_id = launch
        .initial_message
        .as_ref()
        .and_then(|message| message.message_id.clone());
    if let Err(refusal) = state.orchestrator.check_launch(&mut launch).await {
        crate::host::assets::claim::release(&claimed);
        // A project still being cloned fails `ThreadLaunchService` at `resolve-project`.
        if refusal.name == "OrchestrationDispatchCommandError" {
            let command_id = payload.get("commandId").cloned().unwrap_or(Value::Null);
            return Reply::Exit(fail(json!({
                "_tag": "OrchestrationV2ThreadLaunchError",
                "commandId": command_id,
                "projectId": payload.get("projectId").cloned().unwrap_or(Value::Null),
                "message": "Failed to launch thread",
                "cause": {
                    "name": "ThreadLaunchError",
                    "message": format!(
                        "Thread launch {} failed during resolve-project.",
                        command_id.as_str().unwrap_or_default()
                    ),
                    "cause": {"name": refusal.name, "message": refusal.message},
                },
            })));
        }
        return Reply::Exit(fail(json!({
            "_tag": "OrchestrationV2ThreadLaunchError",
            "commandId": payload.get("commandId").cloned().unwrap_or(Value::Null),
            "projectId": payload.get("projectId").cloned().unwrap_or(Value::Null),
            "message": refusal.message,
            "cause": {"message": refusal.message, "name": refusal.name},
        })));
    }
    let launched = state.orchestrator.launch(launch).await;
    if !claimed.is_empty() {
        let accepted = match (&launched, claimed_message_id) {
            (Ok(_), Some(message_id)) => {
                json!({"type": "message.dispatch", "messageId": message_id})
            }
            _ => Value::Null,
        };
        if accepted.is_null() {
            crate::host::assets::claim::release(&claimed);
        } else {
            crate::host::assets::claim::settle_accepted(state, &accepted, claimed).await;
        }
    }
    match launched {
        Ok(launched) => success(json!({
            "threadId": launched.thread_id,
            "projection": launched.projection,
            "resumed": launched.resumed,
            "sequence": launched.sequence,
        })),
        Err(CommitError::Refused(refusal))
            if let Some(cause) = launch_refusal_cause(&refusal.0, &payload["commandId"]) =>
        {
            // Checked before the launch began: the refusal itself is what the user reads.
            let before = cause["name"] == "ThreadManagementProviderInstanceDisabledError";
            Reply::Exit(fail(json!({
                "_tag": "OrchestrationV2ThreadLaunchError",
                "commandId": payload["commandId"],
                "projectId": payload["projectId"],
                "message": if before { &refusal.0 } else { "Failed to launch thread" },
                "cause": if before {
                    cause
                } else {
                    json!({
                        "name": "ThreadLaunchError",
                        "message": format!(
                            "Thread launch {} failed during create-thread.",
                            payload["commandId"].as_str().unwrap_or_default()
                        ),
                        "cause": cause,
                    })
                },
            })))
        }
        Err(error) => Reply::Exit(fail(json!({
            "_tag": "OrchestrationV2ThreadLaunchError",
            "commandId": payload.get("commandId").cloned().unwrap_or(Value::Null),
            "projectId": payload.get("projectId").cloned().unwrap_or(Value::Null),
            "message": "Failed to launch thread",
            "detail": error.to_string(),
        }))),
    }
}

/// The tagged error Node raises for a launch it refuses on its runtime mode or provider.
fn launch_refusal_cause(refusal: &str, command_id: &Value) -> Option<Value> {
    if crate::host::managed_policy::is_ceiling_refusal(refusal) {
        return Some(json!({
            "name": "OrchestratorRuntimeModeAboveCeilingError",
            "message": refusal,
        }));
    }
    provider_gate::refusal_cause(refusal, command_id.as_str().unwrap_or_default())
}

/// `ThreadMessageIntake.launchThread`: the first message's pending uploads, claimed for the
/// thread before it is created.
pub(crate) async fn claim_launch_attachments(
    state: &SharedState,
    launch: &mut t3_protocol::commands::ThreadLaunch,
) -> Result<Vec<std::path::PathBuf>, crate::host::assets::claim::ClaimError> {
    let thread_id = launch.thread_id.clone();
    let Some(message) = launch.initial_message.as_mut() else {
        return Ok(Vec::new());
    };
    let mut attachments: Vec<Value> = message
        .attachments
        .iter()
        .filter_map(|attachment| serde_json::to_value(attachment).ok())
        .collect();
    let mut claimed = crate::host::assets::claim::prepare_launch(
        &state.config.attachments_dir(),
        thread_id.as_deref(),
        &mut attachments,
        message.extra.get_mut("context"),
    )?;
    crate::host::assets::claim::ensure_extracts(&mut claimed).await;
    if !claimed.is_empty() {
        message.attachments = attachments
            .into_iter()
            .filter_map(|attachment| serde_json::from_value(attachment).ok())
            .collect();
    }
    Ok(claimed)
}

/// An `AttachmentClaimError` as `ws.ts` maps it: its message is the user-facing detail.
fn claim_dispatch_error(command: &Value, error: &crate::host::assets::claim::ClaimError) -> Value {
    json!({
        "_tag": "OrchestrationV2DispatchCommandError",
        "commandId": command.get("commandId").cloned().unwrap_or(Value::Null),
        "commandType": command.get("type").cloned().unwrap_or(Value::Null),
        "message": error.0,
        "detail": error.0,
        "cause": {"message": error.0, "name": "AttachmentClaimError"},
    })
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::with_creation_provenance;

    #[test]
    fn client_commands_get_user_provenance_and_lose_server_fields() {
        let mut create = json!({
            "type": "thread.create",
            "createdBy": "agent",
            "linkOrigin": {"kind": "x"},
            "delegatedFrom": {"threadId": "t"},
            "initialMessage": {"text": "hi"},
            "workflowRun": {"id": "w"},
            "creationSource": "mobile",
        });
        with_creation_provenance(&mut create);
        assert_eq!(
            create,
            json!({"type": "thread.create", "createdBy": "user", "creationSource": "mobile"})
        );

        let mut message = json!({"type": "message.dispatch", "createdBy": "agent"});
        with_creation_provenance(&mut message);
        assert_eq!(message["createdBy"], "user");
        assert_eq!(message["creationSource"], "web");

        let mut other = json!({"type": "thread.archive", "createdBy": "agent"});
        with_creation_provenance(&mut other);
        assert_eq!(
            other,
            json!({"type": "thread.archive", "createdBy": "agent"})
        );
    }
}
