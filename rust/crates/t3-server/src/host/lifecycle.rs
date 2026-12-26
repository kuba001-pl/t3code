//! `subscribeServerLifecycle` (`apps/server/src/serverLifecycleEvents.ts`): the welcome and ready
//! events this server published at startup, replayed to each subscriber in sequence order. The
//! stream then stays open; this server publishes nothing after `ready` (no legacy v1 thread
//! migration).

use serde_json::{Value, json};

use crate::config::ServerConfig;

/// `resolveWelcomeBase`: the last segment of the server's cwd names the project.
pub fn project_name(config: &ServerConfig) -> String {
    let cwd = config.cwd.display().to_string();
    cwd.split(['/', '\\'])
        .rfind(|segment| !segment.is_empty())
        .unwrap_or("project")
        .to_owned()
}

/// The snapshot: `welcome` (sequence 1) then `ready` (sequence 2). Auto-bootstrap of a project
/// from the cwd is off for `t3 serve`, so the welcome carries no bootstrap targets.
pub fn events(config: &ServerConfig, environment: &Value, ready_at: &str) -> Vec<Value> {
    vec![
        json!({
            "version": 1,
            "sequence": 1,
            "type": "welcome",
            "payload": {
                "environment": environment,
                "cwd": config.cwd.display().to_string(),
                "projectName": project_name(config),
            },
        }),
        json!({
            "version": 1,
            "sequence": 2,
            "type": "ready",
            "payload": {"at": ready_at, "environment": environment},
        }),
    ]
}

/// The events with `targets` in the welcome one and `update` in the ready one.
pub fn with_targets(
    events: &[Value],
    targets: Option<&serde_json::Map<String, Value>>,
    update: Option<&Value>,
) -> Vec<Value> {
    let mut events = events.to_vec();
    if let Some(update) = update {
        events[1]["payload"]["updateOutcome"] = update.clone();
    }
    if let Some(targets) = targets
        && let Some(payload) = events[0]["payload"].as_object_mut()
    {
        payload.extend(targets.clone());
    }
    events
}
