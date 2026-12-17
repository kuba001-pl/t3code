//! RPC method table: the required scope per method (`apps/server/src/auth/RpcAuthorization.ts`)
//! and the handlers this server implements. Unknown methods fail per request exactly like the
//! TS server (`Die` with `Unknown request tag: <tag>`), never with a socket-wide `Defect`.

use serde_json::{Value, json};
use t3_protocol::rpc::{CauseReason, Exit};

use crate::SharedState;
use crate::auth::{Session, legacy_parent};
use crate::orchestration::engine::CommitError;
use crate::orchestration::thread::{
    ThreadReadError, read_thread_projection_slice, read_thread_snapshot,
};
use crate::orchestration::{live, shell};
use crate::server_config;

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
        | "orchestration.getTurnDiff"
        | "orchestration.getFullThreadDiff"
        | "orchestration.getThreadProjection" => (READ, Kind::Unary),
        "orchestration.subscribeShell"
        | "orchestration.subscribeThread"
        | "orchestration.subscribePromptSuggestion" => (READ, Kind::Stream),
        "orchestration.dispatchCommand"
        | "orchestration.launchThread"
        | "orchestration.forceStopThread"
        | "projects.mutate" => ("orchestration:operate", Kind::Unary),
        "server.updateProvider" => ("providers:manage", Kind::Unary),
        "server.searchAcpRegistry"
        | "server.listAcpRegistrySessions"
        | "server.listAcpRegistryProviders" => (READ, Kind::Unary),
        "server.deleteAcpRegistrySession" => ("orchestration:operate", Kind::Unary),
        "provider.install.subscribe" => (READ, Kind::Stream),
        "provider.auth.subscribe" => ("providers:manage", Kind::Stream),
        "provider.install.start"
        | "provider.install.cancel"
        | "provider.install.remove"
        | "provider.auth.start"
        | "provider.auth.respond"
        | "provider.auth.complete"
        | "provider.auth.cancel"
        | "provider.auth.removeMethod"
        | "provider.auth.logout" => ("providers:manage", Kind::Unary),
        "server.acceptAcpRegistryUrlAuth"
        | "server.setAcpRegistryProvider"
        | "server.disableAcpRegistryProvider"
        | "server.logoutAcpRegistry" => ("providers:manage", Kind::Unary),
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
        "server.getConfig" => success(server_config::build_config(
            &state.config_inputs(session.settings_client),
            false,
        )),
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
            match crate::provider::setup::install_subscribe(&state.orchestrator.providers, &payload)
            {
                Ok(value) => Reply::Stream(vec![value]),
                Err(error) => Reply::Exit(fail(error)),
            }
        }
        "provider.install.start" | "provider.install.cancel" | "provider.install.remove" => {
            match crate::provider::setup::install(&state.orchestrator.providers, tag, &payload) {
                Ok(value) => success(value),
                Err(error) => Reply::Exit(fail(error)),
            }
        }
        "provider.auth.subscribe"
        | "provider.auth.start"
        | "provider.auth.respond"
        | "provider.auth.complete"
        | "provider.auth.cancel"
        | "provider.auth.removeMethod"
        | "provider.auth.logout" => Reply::Exit(fail(crate::provider::setup::auth(
            &state.orchestrator.providers,
            tag,
            &payload,
        ))),
        "server.refreshProviders" => {
            let providers = state.orchestrator.providers.status.refresh().await;
            success(json!({"providers": providers}))
        }
        "orchestration.subscribeShell" => {
            // Subscribed before the snapshot read, so no commit falls between them.
            let published = state.orchestrator.engine.subscribe();
            match state.read(shell::read_shell_snapshot).await {
                Ok(snapshot) => {
                    let after = snapshot["snapshotSequence"].as_i64().unwrap_or_default();
                    let mut values = vec![json!({"kind": "snapshot", "snapshot": snapshot})];
                    if payload.get("requestCompletionMarker") == Some(&json!(true)) {
                        values.push(json!({"kind": "synchronized"}));
                    }
                    let engine = state.orchestrator.engine.clone();
                    Reply::Live(values, live::shell(engine, published, after))
                }
                Err(error) => Reply::Exit(fail(snapshot_error(format!(
                    "Failed to load the orchestration shell: {error}"
                )))),
            }
        }
        "orchestration.dispatchCommand" => dispatch_command(state, payload).await,
        "orchestration.launchThread" => launch_thread(state, payload).await,
        "orchestration.forceStopThread" => force_stop_thread(state, &payload).await,
        "projects.mutate" => {
            let command_id = payload.get("commandId").cloned().unwrap_or(Value::Null);
            match state.orchestrator.mutate_project(payload).await {
                Ok(project) => success(project),
                Err(message) => Reply::Exit(fail(json!({
                    "_tag": "ProjectMutationError",
                    "commandId": command_id,
                    "message": message,
                }))),
            }
        }
        "orchestration.getArchivedShellSnapshot" => {
            match state.read(shell::read_archived_shell_snapshot).await {
                Ok(snapshot) => success(snapshot),
                Err(error) => Reply::Exit(fail(snapshot_error(error))),
            }
        }
        "orchestration.subscribeThread" => subscribe_thread(state, payload).await,
        "orchestration.getThreadProjection" => get_thread_projection(state, payload).await,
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
        "orchestration.getTurnDiff" | "orchestration.getFullThreadDiff" => {
            turn_diff(state, tag, &payload).await
        }
        _ => Reply::Exit(die(format!("Unknown request tag: {tag}"))),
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
    let read_id = thread_id.clone();
    let published = state.orchestrator.engine.subscribe();
    let result = state
        .read(move |connection| Ok(read_thread_snapshot(connection, &read_id)))
        .await
        .map_err(ThreadReadError::from)
        .and_then(|inner| inner);
    match result {
        Ok(snapshot) => {
            let after = snapshot.snapshot_sequence;
            let mut values = vec![json!({
                "kind": "snapshot",
                "snapshotSequence": snapshot.snapshot_sequence,
                "projection": snapshot.projection,
            })];
            if payload.get("requestCompletionMarker") == Some(&json!(true)) {
                values.push(json!({"kind": "synchronized"}));
            }
            let live = live::thread(published, thread_id.clone(), after);
            if payload.get("acceptTextDeltas") == Some(&json!(true)) {
                let (values, live) = crate::orchestration::text_deltas::encode_stream(values, live);
                return Reply::Live(values, live);
            }
            Reply::Live(values, live)
        }
        Err(error) => Reply::Exit(fail(json!({
            "_tag": "OrchestrationV2GetThreadProjectionError",
            "threadId": thread_id,
            "message": format!("Failed to load orchestration V2 thread {thread_id}"),
            "cause": {"name": "OrchestratorProjectionError", "message": error.to_string()},
        }))),
    }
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
    let result = state
        .read(move |connection| Ok(read_thread_projection_slice(connection, &payload, &read_id)))
        .await
        .map_err(ThreadReadError::from)
        .and_then(|inner| inner);
    let cause = match &result {
        Ok(_) => Value::Null,
        Err(error @ ThreadReadError::NotFound(_)) => json!({
            "name": "OrchestratorProjectionError",
            "message": format!("Failed to load orchestration projection for thread {thread_id}."),
            "cause": {"name": "ProjectionStoreThreadNotFoundError", "message": error.to_string()},
        }),
        Err(error) => json!({"name": "OrchestratorProjectionError", "message": error.to_string()}),
    };
    match result {
        Ok(projection) => success(projection),
        Err(_) => Reply::Exit(fail(json!({
            "_tag": "OrchestrationV2GetThreadProjectionError",
            "threadId": thread_id,
            "message": format!("Failed to load orchestration V2 thread {thread_id}"),
            "cause": cause,
        }))),
    }
}

fn dispatch_error(command: &Value, error: &CommitError) -> Value {
    let command_id = command.get("commandId").cloned().unwrap_or(Value::Null);
    let command_type = command.get("type").cloned().unwrap_or(Value::Null);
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
    if let CommitError::Refused(refusal) = error {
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

async fn dispatch_command(state: &SharedState, mut payload: Value) -> Reply {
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
        Err(CommitError::Invalid(error)) => Reply::Exit(die(format!(
            "Expected OrchestrationV2Command, got an undecodable payload: {error}"
        ))),
        Err(error) => Reply::Exit(fail(dispatch_error(&payload, &error))),
    }
}

async fn launch_thread(state: &SharedState, payload: Value) -> Reply {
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
    if let Some(message) = launch.initial_message.as_mut() {
        message.extra.remove("senderThreadId");
    }
    let claimed = match claim_launch_attachments(state, &mut launch) {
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
        Err(error) => Reply::Exit(fail(json!({
            "_tag": "OrchestrationV2ThreadLaunchError",
            "commandId": payload.get("commandId").cloned().unwrap_or(Value::Null),
            "projectId": payload.get("projectId").cloned().unwrap_or(Value::Null),
            "message": "Failed to launch thread",
            "detail": error.to_string(),
        }))),
    }
}

/// `ThreadMessageIntake.launchThread`: the first message's pending uploads, claimed for the
/// thread before it is created.
fn claim_launch_attachments(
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
    let claimed = crate::host::assets::claim::prepare_launch(
        &state.config.attachments_dir(),
        thread_id.as_deref(),
        &mut attachments,
        message.extra.get_mut("context"),
    )?;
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
