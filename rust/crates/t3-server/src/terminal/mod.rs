//! Terminal RPCs: `terminal.*` and `subscribeTerminalMetadata` (`apps/server/src/terminal`,
//! handlers in `apps/server/src/ws.ts`). Scopes follow `RpcAuthorization.ts`.

pub mod history;
pub mod manager;

use serde_json::Value;

use crate::SharedState;
use crate::auth::Session;
use crate::rpc::Reply;
use crate::workspace::wire::{fail, non_blank, require, success};

const OPERATE: &str = "terminal:operate";
const READ: &str = "terminal:read";

fn scope(tag: &str) -> Option<&'static str> {
    Some(match tag {
        "terminal.open" | "terminal.attach" | "terminal.write" | "terminal.resize"
        | "terminal.clear" | "terminal.close" => OPERATE,
        "terminal.observe" | "subscribeTerminalMetadata" => READ,
        _ => return None,
    })
}

fn terminal_shell(state: &SharedState) -> Option<String> {
    crate::server_config::read_settings(&state.config.settings_path())
        .get("terminalShell")
        .and_then(Value::as_str)
        .map(str::to_owned)
        .filter(|s| !s.trim().is_empty())
}

async fn prepare(
    state: &SharedState,
    input: &mut Value,
) -> Result<tokio::sync::OwnedRwLockReadGuard<()>, Value> {
    if let Some(instance_id) = input["providerInstanceId"].as_str().map(str::to_owned) {
        let settings = crate::server_config::read_settings(&state.config.settings_path());
        let given = &input["env"];
        let (env, unset) = crate::provider::vendor_path::terminal(&settings, &instance_id, given)?;
        input["env"] = env;
        input["unsetEnv"] = unset.into();
    }
    let engine = &state.orchestrator.engine;
    Ok(crate::workspace::worktree_restore::prepare_terminal(engine, input).await)
}

/// Handles `tag` if it is a terminal method.
pub async fn dispatch(
    state: &SharedState,
    session: &Session,
    tag: &str,
    payload: &Value,
) -> Option<Reply> {
    let scope = scope(tag)?;
    if let Some(denied) = require(session, &[scope]) {
        return Some(denied);
    }
    let manager = manager::get();
    manager.set_logs_dir(state.config.logs_dir().join("terminals"));
    if tag == "subscribeTerminalMetadata" {
        return Some(Reply::Feed(manager.subscribe_metadata()));
    }
    let checked = non_blank(payload, "threadId").and_then(|_| {
        if tag == "terminal.close" {
            Ok("")
        } else {
            non_blank(payload, "terminalId")
        }
    });
    if let Err(reply) = checked {
        return Some(reply);
    }
    // Whatever opens a terminal in a removed worktree brings the worktree back first.
    let mut prepared = payload.clone();
    let lease = match tag {
        "terminal.open" => Some(prepare(state, &mut prepared).await),
        "terminal.attach" if !manager.is_running(payload) => {
            Some(prepare(state, &mut prepared).await)
        }
        _ => None,
    };
    let _lease = match lease.transpose() {
        Ok(lease) => lease,
        Err(error) => return Some(fail(error)),
    };
    let payload = &prepared;
    Some(match tag {
        "terminal.open" => {
            if let Err(reply) = non_blank(payload, "cwd") {
                return Some(reply);
            }
            match manager.open(payload, terminal_shell(state)) {
                Ok(snapshot) => success(snapshot),
                Err(error) => fail(error.to_wire()),
            }
        }
        "terminal.attach" | "terminal.observe" => {
            match manager.attach(payload, tag == "terminal.attach", terminal_shell(state)) {
                Ok(rx) => Reply::Feed(rx),
                Err(error) => fail(error.to_wire()),
            }
        }
        "terminal.write" => match manager.write(payload) {
            Ok(()) => success(Value::Null),
            Err(error) => fail(error.to_wire()),
        },
        "terminal.resize" => {
            manager.resize(payload);
            success(Value::Null)
        }
        "terminal.clear" => match manager.clear(payload) {
            Ok(()) => success(Value::Null),
            Err(error) => fail(error.to_wire()),
        },
        "terminal.close" => {
            manager.close(payload).await;
            success(Value::Null)
        }
        _ => crate::workspace::wire::die(format!("Unknown request tag: {tag}")),
    })
}
