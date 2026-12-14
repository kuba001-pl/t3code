//! `BackgroundPolicy` (`apps/server/src/background/BackgroundPolicy.ts`): client activity leases
//! from `server.reportClientActivity`, keyed by auth session, RPC client (the socket) and the
//! client's own id, and the checks background work asks before it runs. This server has no
//! host power monitor, so the host itself is never constrained.

use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use serde_json::{Map, Value};

const DEFAULT_LEASE_TTL_MS: f64 = 45_000.0;
const MAX_LEASE_TTL_MS: f64 = 120_000.0;
const MAX_LEASES_PER_RPC_CLIENT: usize = 16;

type LeaseKey = (String, u64, String);

struct Lease {
    updated_at: Instant,
    expires_at: Instant,
    report: Value,
}

#[derive(Default)]
pub struct Policy {
    leases: Mutex<HashMap<LeaseKey, Lease>>,
}

/// The process-wide policy.
pub fn get() -> &'static Policy {
    static POLICY: OnceLock<Policy> = OnceLock::new();
    POLICY.get_or_init(Policy::default)
}

/// `scopeKey`.
pub fn scope_key(scope: &Value) -> String {
    let kind = scope["type"].as_str().unwrap_or_default();
    let field = |key: &str| scope[key].as_str().unwrap_or_default();
    match kind {
        "provider-status" => match scope["instanceId"].as_str() {
            Some(instance) if !instance.is_empty() => format!("{kind}:{instance}"),
            _ => kind.to_owned(),
        },
        "vcs-status" | "git-refs" => format!("{kind}:{}", field("cwd")),
        "thread" => format!("{kind}:{}", field("threadId")),
        _ => kind.to_owned(),
    }
}

fn flag(report: &Value, key: &str) -> bool {
    report[key].as_bool() == Some(true)
}

fn foreground(report: &Value) -> bool {
    flag(report, "visible") && (flag(report, "focused") || flag(report, "recentlyInteracted"))
}

fn client_constrained(report: &Value, pause_when_client_low_power: bool) -> bool {
    pause_when_client_low_power && report["lowPowerMode"] == "true"
}

impl Policy {
    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<LeaseKey, Lease>> {
        self.leases
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// `reportClientActivity`: renews this client's lease; a socket keeps at most 16, the
    /// oldest giving way.
    pub fn report(&self, session_id: &str, rpc_client_id: u64, report: &Value) {
        let ttl = report["ttlMs"]
            .as_f64()
            .unwrap_or(DEFAULT_LEASE_TTL_MS)
            .clamp(1_000.0, MAX_LEASE_TTL_MS);
        let now = Instant::now();
        let key = (
            session_id.to_owned(),
            rpc_client_id,
            report["clientId"].as_str().unwrap_or_default().to_owned(),
        );
        let mut leases = self.lock();
        leases.retain(|_, lease| lease.expires_at > now);
        if !leases.contains_key(&key) {
            let mut same_client: Vec<(&LeaseKey, Instant)> = leases
                .iter()
                .filter(|(other, _)| other.0 == key.0 && other.1 == key.1)
                .map(|(other, lease)| (other, lease.updated_at))
                .collect();
            if same_client.len() >= MAX_LEASES_PER_RPC_CLIENT {
                same_client.sort_by_key(|(_, updated)| *updated);
                let oldest = same_client[0].0.clone();
                leases.remove(&oldest);
            }
        }
        leases.insert(
            key,
            Lease {
                updated_at: now,
                expires_at: now + Duration::from_millis(ttl as u64),
                report: report.clone(),
            },
        );
    }

    /// `removeRpcClient`: a closed socket's leases go with it.
    pub fn remove_rpc_client(&self, session_id: &str, rpc_client_id: u64) {
        self.lock()
            .retain(|key, _| !(key.0 == session_id && key.1 == rpc_client_id));
    }

    fn active_reports(&self) -> Vec<Value> {
        let now = Instant::now();
        self.lock()
            .values()
            .filter(|lease| lease.expires_at > now)
            .map(|lease| lease.report.clone())
            .collect()
    }

    /// `shouldRunScopeWork`: an active lease names the scope and is not paused for low power;
    /// outside the performance profile it must also be in the foreground.
    pub fn should_run_scope_work(&self, scope: &Value, settings: &Map<String, Value>) -> bool {
        let (profile, pause_low_power) =
            crate::host::settings_patch::background_lease_policy(settings);
        let key = scope_key(scope);
        self.active_reports().iter().any(|report| {
            let has_scope = report["scopes"]
                .as_array()
                .into_iter()
                .flatten()
                .any(|scope| scope_key(scope) == key);
            has_scope
                && !client_constrained(report, pause_low_power)
                && (profile == "performance" || foreground(report))
        })
    }

    /// `shouldRunOpportunisticWork`: a foreground lease not paused for low power.
    pub fn should_run_opportunistic_work(&self, settings: &Map<String, Value>) -> bool {
        let (_, pause_low_power) = crate::host::settings_patch::background_lease_policy(settings);
        self.active_reports()
            .iter()
            .any(|report| foreground(report) && !client_constrained(report, pause_low_power))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn report(client: &str, scopes: Value, visible: bool) -> Value {
        json!({"clientId": client, "clientKind": "web", "visible": visible, "focused": true,
            "recentlyInteracted": false, "scopes": scopes})
    }

    #[test]
    fn leases_follow_their_socket_and_cap_at_sixteen() {
        let policy = Policy::default();
        let settings = Map::new();
        let scope = json!({"type": "vcs-status", "cwd": "/repo"});
        policy.report("s", 1, &report("a", json!([scope]), true));
        assert!(policy.should_run_scope_work(&scope, &settings));
        assert!(
            !policy
                .should_run_scope_work(&json!({"type": "vcs-status", "cwd": "/other"}), &settings)
        );
        policy.remove_rpc_client("s", 1);
        assert!(!policy.should_run_scope_work(&scope, &settings));
        assert!(!policy.should_run_opportunistic_work(&settings));
        for index in 0..20 {
            policy.report("s", 2, &report(&format!("c{index}"), json!([]), true));
        }
        policy.report("s", 3, &report("other", json!([]), true));
        let per_socket = policy.lock().keys().filter(|key| key.1 == 2).count();
        assert_eq!(per_socket, 16);
        assert!(policy.lock().keys().any(|key| key.2 == "c19"));
        assert!(!policy.lock().keys().any(|key| key.2 == "c0"));
    }

    #[test]
    fn background_leases_only_count_under_performance() {
        let policy = Policy::default();
        let scope = json!({"type": "vcs-status", "cwd": "/repo"});
        policy.report("s", 1, &report("a", json!([scope]), false));
        assert!(!policy.should_run_scope_work(&scope, &Map::new()));
        let performance: Map<String, Value> =
            serde_json::from_value(json!({"backgroundActivity": {"schemaVersion": 1, "profile": "performance", "overrides": {}}}))
                .unwrap();
        assert!(policy.should_run_scope_work(&scope, &performance));
    }
}
