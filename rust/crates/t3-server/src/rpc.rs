//! RPC method table: the required scope per method (`apps/server/src/auth/RpcAuthorization.ts`)
//! and the handlers this server implements. Unknown methods fail per request exactly like the
//! TS server (`Die` with `Unknown request tag: <tag>`), never with a socket-wide `Defect`.

use serde_json::{Value, json};
use t3_protocol::rpc::{CauseReason, Exit};

use crate::SharedState;
use crate::auth::{Session, legacy_parent};
use crate::orchestration::shell;
use crate::orchestration::thread::{ThreadReadError, read_thread_snapshot};
use crate::server_config;

pub enum Reply {
    /// Ends the request (unary result, or a stream's failure).
    Exit(Exit),
    /// Opens a stream: these values as its first chunk, then it stays open.
    Stream(Vec<Value>),
    /// Opens a stream whose chunks arrive on this channel.
    Live(tokio::sync::mpsc::Receiver<Vec<Value>>),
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
        | "server.getSettings"
        | "server.refreshProviders"
        | "orchestration.getArchivedShellSnapshot" => (READ, Kind::Unary),
        "subscribeServerConfig"
        | "orchestration.subscribeShell"
        | "orchestration.subscribeThread" => (READ, Kind::Stream),
        _ => return None,
    })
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
    let Some((scope, _kind)) = method(tag) else {
        eprintln!("rpc: {tag} is not implemented by this server");
        return Reply::Exit(die(format!("Unknown request tag: {tag}")));
    };
    if !session.has_scope(scope) {
        return Reply::Exit(fail(authorization_error(scope)));
    }
    match tag {
        "server.probe" => success(json!({"serverTime": crate::time::now_iso()})),
        "server.getConfig" => success(server_config::build_config(
            &state.config_inputs(session.settings_client),
            false,
        )),
        "server.getSettings" => success(server_config::client_settings(
            &server_config::read_settings(&state.config.settings_path()),
            session.settings_client,
        )),
        "server.refreshProviders" => {
            let settings = server_config::read_settings(&state.config.settings_path());
            let providers = server_config::read_providers(&state.config.caches_dir(), &settings);
            success(json!({"providers": providers}))
        }
        "subscribeServerConfig" => Reply::Stream(vec![server_config::first_event(
            &state.config_inputs(session.settings_client),
            &payload,
        )]),
        "orchestration.subscribeShell" => match state.read(shell::read_shell_snapshot).await {
            Ok(snapshot) => {
                let mut values = vec![json!({"kind": "snapshot", "snapshot": snapshot})];
                if payload.get("requestCompletionMarker") == Some(&json!(true)) {
                    values.push(json!({"kind": "synchronized"}));
                }
                Reply::Stream(values)
            }
            Err(error) => Reply::Exit(fail(snapshot_error(format!(
                "Failed to load the orchestration shell: {error}"
            )))),
        },
        "orchestration.getArchivedShellSnapshot" => {
            match state.read(shell::read_archived_shell_snapshot).await {
                Ok(snapshot) => success(snapshot),
                Err(error) => Reply::Exit(fail(snapshot_error(error))),
            }
        }
        "orchestration.subscribeThread" => subscribe_thread(state, payload).await,
        _ => Reply::Exit(die(format!("Unknown request tag: {tag}"))),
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
    let result = state
        .read(move |connection| Ok(read_thread_snapshot(connection, &read_id)))
        .await
        .map_err(ThreadReadError::from)
        .and_then(|inner| inner);
    match result {
        Ok(snapshot) => {
            let mut values = vec![json!({
                "kind": "snapshot",
                "snapshotSequence": snapshot.snapshot_sequence,
                "projection": snapshot.projection,
            })];
            if payload.get("requestCompletionMarker") == Some(&json!(true)) {
                values.push(json!({"kind": "synchronized"}));
            }
            Reply::Stream(values)
        }
        Err(error) => Reply::Exit(fail(json!({
            "_tag": "OrchestrationV2GetThreadProjectionError",
            "threadId": thread_id,
            "message": format!("Failed to load orchestration V2 thread {thread_id}"),
            "cause": {"name": "OrchestratorProjectionError", "message": error.to_string()},
        }))),
    }
}
