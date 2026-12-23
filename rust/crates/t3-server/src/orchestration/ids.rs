//! Deterministic ids, spelled exactly as `OrchestrationIdAllocator` derives them, so a database
//! written here reads the same to the Node server (`apps/server/src/orchestration-v2/ids.ts`).

use uuid::Uuid;

/// JavaScript `encodeURIComponent`.
pub fn enc(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for byte in text.bytes() {
        if byte.is_ascii_alphanumeric() || b"-_.!~*'()".contains(&byte) {
            out.push(byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

pub fn uuid() -> String {
    Uuid::new_v4().to_string()
}

/// Event ids are time-ordered so the log reads in commit order.
pub fn event() -> String {
    format!("event:{}", Uuid::now_v7())
}

pub fn run(thread_id: &str, ordinal: i64) -> String {
    format!("run:thread:{}:ordinal:{ordinal}", enc(thread_id))
}

pub fn root_node(run_id: &str) -> String {
    format!("node:run:{}:root", enc(run_id))
}

/// `rootNodeAttempt`: the root node of a run's later attempt.
pub fn root_node_attempt(run_id: &str, attempt_ordinal: i64) -> String {
    format!("node:run:{}:attempt:{attempt_ordinal}:root", enc(run_id))
}

pub fn attempt(run_id: &str, ordinal: i64) -> String {
    format!("run-attempt:run:{}:attempt:{ordinal}", enc(run_id))
}

pub fn user_turn_item(message_id: &str) -> String {
    format!("turn-item:message:{}", enc(message_id))
}

pub fn run_signal_item(run_id: &str, signal: &str) -> String {
    format!("turn-item:run:{}:signal:{signal}", enc(run_id))
}

pub fn root_scope(thread_id: &str) -> String {
    format!("checkpoint-scope:thread:{}:name:root", enc(thread_id))
}

/// `repository` is the tracked path, which stays the same in every worktree.
pub fn repository_scope(thread_id: &str, repository: &str) -> String {
    format!(
        "checkpoint-scope:thread:{}:name:{}",
        enc(thread_id),
        enc(&format!("repository:{repository}"))
    )
}

pub fn checkpoint(scope_id: &str, ordinal: i64) -> String {
    format!("checkpoint:scope:{}:name:{ordinal}", enc(scope_id))
}

pub fn provider_session(instance_id: &str, thread_id: &str) -> String {
    format!(
        "provider-session:provider-instance:{}:thread:{}:{}",
        enc(instance_id),
        enc(thread_id),
        uuid()
    )
}

/// The provider thread a run reserves before its agent reports a native id.
pub fn pending_provider_thread(driver: &str, run_id: &str) -> String {
    provider_thread(driver, &format!("pending:{run_id}"))
}

pub fn provider_thread(driver: &str, native_thread_id: &str) -> String {
    format!(
        "provider-thread:provider:{driver}:native-thread:{}",
        enc(native_thread_id)
    )
}

/// Items a provider reports are keyed by their instance-scoped native id.
pub fn native_key(instance_id: &str, native_id: &str) -> String {
    format!("provider-instance:{instance_id}:{native_id}")
}

pub fn provider_node(driver: &str, key: &str) -> String {
    format!("node:provider:{driver}:native-item:{}", enc(key))
}

pub fn provider_turn_item(driver: &str, key: &str) -> String {
    format!("turn-item:provider:{driver}:native-item:{}", enc(key))
}

pub fn provider_message(driver: &str, key: &str) -> String {
    format!("message:provider:{driver}:native-item:{}", enc(key))
}

pub fn provider_turn(driver: &str, key: &str) -> String {
    format!("provider-turn:provider:{driver}:native-turn:{}", enc(key))
}

pub fn runtime_request(driver: &str, provider_turn_id: &str, native_request_id: &str) -> String {
    format!(
        "runtime-request:provider:{driver}:provider-turn:{}:native-request:{}:{}",
        enc(provider_turn_id),
        enc(native_request_id),
        uuid()
    )
}

/// A request no provider turn owns.
pub fn runless_runtime_request(driver: &str, native_request_id: &str) -> String {
    format!(
        "runtime-request:provider:{driver}:native-request:{}:{}",
        enc(native_request_id),
        uuid()
    )
}

pub fn approval_node(request_id: &str) -> String {
    format!("node:runtime-request:{}", enc(request_id))
}

pub fn approval_turn_item(request_id: &str) -> String {
    format!("turn-item:runtime-request:{}", enc(request_id))
}

pub fn plan(thread_id: &str, driver: &str, run_id: &str) -> String {
    format!(
        "plan:thread:{}:provider:{}:run:{}:{}",
        enc(thread_id),
        enc(driver),
        enc(run_id),
        uuid()
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matches_node_spellings() {
        let run = run("5ae1", 1);
        assert_eq!(run, "run:thread:5ae1:ordinal:1");
        assert_eq!(
            root_node(&run),
            "node:run:run%3Athread%3A5ae1%3Aordinal%3A1:root"
        );
        assert_eq!(
            pending_provider_thread("acpRegistry", &run),
            "provider-thread:provider:acpRegistry:native-thread:pending%3Arun%3Athread%3A5ae1%3Aordinal%3A1"
        );
        assert_eq!(enc("a b/c?d=é"), "a%20b%2Fc%3Fd%3D%C3%A9");
        assert_eq!(enc("-_.!~*'()"), "-_.!~*'()");
    }
}
