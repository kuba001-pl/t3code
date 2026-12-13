//! T3's own MCP server in provider sessions (`McpProviderSessions` and
//! `ProviderSessionManager.prepareMcpSession` / `clearMcpSession`): each thread whose agent runs
//! gets a thread-bound `/mcp` credential, reused while it stays valid for the same instance and
//! capabilities. A credential lives as long as a provider process holds it; when the last process
//! holding a thread's credential ends, the credential is revoked.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use serde_json::{Map, Value};

use super::lock;
use crate::mcp::registry::Registry;
use crate::mcp::sessions::{self, CredentialRequest, McpProviderSessionConfig};

/// Where agents reach this server's `/mcp`.
pub struct McpHost {
    pub registry: Arc<Registry>,
    pub environment_id: String,
    pub endpoint: String,
}

/// `endpoint` in `McpSessionRegistry`: the bound address, a wildcard bind reached on loopback.
pub fn endpoint(address: std::net::SocketAddr) -> String {
    let host = match address.ip() {
        ip if ip.is_unspecified() => "127.0.0.1".to_owned(),
        std::net::IpAddr::V4(ip) => ip.to_string(),
        std::net::IpAddr::V6(ip) => format!("[{ip}]"),
    };
    format!("http://{host}:{}{}", address.port(), crate::mcp::MCP_PATH)
}

/// What the thread's agent may reach (`agentAccessSettings`).
pub struct Access {
    pub browser: bool,
    pub device: bool,
}

/// `resolveProjectSettings(...).enableAgentBrowserAccess` and `enableDeviceSupport &&
/// enableAgentDeviceAccess`, with the contracts' defaults.
pub fn access(settings: &Map<String, Value>, project_id: &str) -> Access {
    let setting = |key: &str, default: bool| {
        settings
            .get("projectSettingsOverrides")
            .and_then(|overrides| overrides.get(project_id))
            .and_then(|overrides| overrides.get(key))
            .or_else(|| settings.get(key))
            .and_then(Value::as_bool)
            .unwrap_or(default)
    };
    let device_support = settings
        .get("enableDeviceSupport")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    Access {
        browser: setting("enableAgentBrowserAccess", true),
        device: device_support && setting("enableAgentDeviceAccess", false),
    }
}

#[derive(Default)]
pub struct McpSessions {
    host: OnceLock<McpHost>,
    /// The credential each thread's agents are given (`McpProviderSessions.read`).
    threads: Mutex<HashMap<String, McpProviderSessionConfig>>,
    /// Live processes holding a thread's credential: `(holder, credential id)`.
    holders: Mutex<HashMap<String, Vec<(u64, String)>>>,
    next_holder: AtomicU64,
}

/// A provider process's hold on its thread's credential; dropping it releases the hold.
pub struct McpLease {
    sessions: Arc<McpSessions>,
    thread_id: String,
    holder: u64,
}

impl Drop for McpLease {
    fn drop(&mut self) {
        self.sessions.release(&self.thread_id, self.holder);
    }
}

impl McpSessions {
    /// Called once the server knows its address; without it agents run without T3 tools.
    pub fn attach(&self, host: McpHost) {
        let _ = self.host.set(host);
    }

    pub fn read(&self, thread_id: &str) -> Option<McpProviderSessionConfig> {
        lock(&self.threads).get(thread_id).cloned()
    }

    /// `prepareMcpSession`: the thread's credential if it still resolves for this instance and
    /// these capabilities, else the thread's old credentials revoked and a new one issued.
    /// `true` with the config when it was issued now.
    pub fn prepare(
        &self,
        request: &CredentialRequest<'_>,
    ) -> Option<(McpProviderSessionConfig, bool)> {
        let host = self.host.get()?;
        let mut threads = lock(&self.threads);
        if let Some(existing) = threads.get(request.thread_id)
            && let Some(resolved) = host.registry.resolve(existing.token())
        {
            let has = |capability: &str| resolved.capabilities.iter().any(|c| c == capability);
            if resolved.thread_id == request.thread_id
                && resolved.provider_instance_id == request.provider_instance_id
                && has("preview") == request.browser_tools
                && has("device") == request.device_tools
                && has("background-wait") == request.background_wait
                && resolved.subagent == request.subagent
            {
                return Some((existing.clone(), false));
            }
        }
        host.registry.revoke_thread(request.thread_id);
        let config = sessions::issue(
            &host.registry,
            &host.environment_id,
            &host.endpoint,
            request,
        );
        threads.insert(request.thread_id.to_owned(), config.clone());
        Some((config, true))
    }

    /// Records that a live process holds `config`, until the lease drops.
    pub fn hold(self: &Arc<Self>, config: &McpProviderSessionConfig) -> McpLease {
        let holder = self.next_holder.fetch_add(1, Ordering::Relaxed);
        lock(&self.holders)
            .entry(config.thread_id.clone())
            .or_default()
            .push((holder, config.provider_session_id.clone()));
        McpLease {
            sessions: self.clone(),
            thread_id: config.thread_id.clone(),
            holder,
        }
    }

    /// The process ended: its credential is revoked unless another live process still holds
    /// the thread (`releaseEntry`'s `heldElsewhere`).
    fn release(&self, thread_id: &str, holder: u64) {
        let credential = {
            let mut holders = lock(&self.holders);
            let Some(held) = holders.get_mut(thread_id) else {
                return;
            };
            let Some(index) = held.iter().position(|(id, _)| *id == holder) else {
                return;
            };
            let (_, credential) = held.remove(index);
            if !held.is_empty() {
                return;
            }
            holders.remove(thread_id);
            credential
        };
        self.clear(thread_id, Some(&credential));
    }

    /// `clearMcpSession`: one credential, or every credential of the thread.
    pub fn clear(&self, thread_id: &str, credential: Option<&str>) {
        let Some(host) = self.host.get() else {
            return;
        };
        let mut threads = lock(&self.threads);
        match credential {
            Some(credential) => {
                host.registry.revoke_provider_session(credential);
                if threads
                    .get(thread_id)
                    .is_some_and(|config| config.provider_session_id == credential)
                {
                    threads.remove(thread_id);
                }
            }
            None => {
                host.registry.revoke_thread(thread_id);
                threads.remove(thread_id);
            }
        }
    }

    /// A provider turn keeps the thread's credentials alive (`touchActiveMcpThread`).
    pub fn touch(&self, thread_id: &str) {
        if let Some(host) = self.host.get() {
            host.registry.touch(thread_id);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn sessions() -> Arc<McpSessions> {
        let sessions = Arc::new(McpSessions::default());
        sessions.attach(McpHost {
            registry: Arc::default(),
            environment_id: "env-1".into(),
            endpoint: "http://127.0.0.1:3773/mcp".into(),
        });
        sessions
    }

    fn request<'a>(thread_id: &'a str, instance: &'a str) -> CredentialRequest<'a> {
        CredentialRequest {
            thread_id,
            provider_instance_id: instance,
            browser_tools: true,
            device_tools: false,
            background_wait: false,
            subagent: false,
        }
    }

    #[test]
    fn credentials_are_reused_until_the_last_holder_ends() {
        let sessions = sessions();
        let registry = sessions.host.get().unwrap().registry.clone();
        let (first, issued) = sessions.prepare(&request("t1", "codex")).unwrap();
        assert!(issued);
        let codex = sessions.hold(&first);
        let (again, issued) = sessions.prepare(&request("t1", "codex")).unwrap();
        assert!(!issued);
        assert_eq!(again, first);
        let second = sessions.hold(&again);
        drop(codex);
        assert!(registry.resolve(first.token()).is_some(), "still held");
        drop(second);
        assert!(
            registry.resolve(first.token()).is_none(),
            "revoked with its last holder"
        );
        assert!(sessions.read("t1").is_none());

        // Another instance replaces the thread's credential.
        let (claude, _) = sessions.prepare(&request("t1", "codex")).unwrap();
        let (other, issued) = sessions.prepare(&request("t1", "claudeAgent")).unwrap();
        assert!(issued);
        assert!(registry.resolve(claude.token()).is_none());
        assert!(registry.resolve(other.token()).is_some());
        sessions.clear("t1", None);
        assert!(registry.resolve(other.token()).is_none());
    }

    #[test]
    fn access_follows_project_overrides_and_defaults() {
        let settings = json!({"enableDeviceSupport": true, "enableAgentDeviceAccess": true,
            "projectSettingsOverrides": {"p1": {"enableAgentBrowserAccess": false}}});
        let settings = settings.as_object().unwrap();
        let p1 = access(settings, "p1");
        assert!(!p1.browser && p1.device);
        let p2 = access(settings, "p2");
        assert!(p2.browser && p2.device);
        let none = access(&Map::new(), "p1");
        assert!(none.browser && !none.device);
    }

    #[test]
    fn endpoints_name_the_bound_address() {
        assert_eq!(
            endpoint("0.0.0.0:3773".parse().unwrap()),
            "http://127.0.0.1:3773/mcp"
        );
        assert_eq!(
            endpoint("[::1]:3773".parse().unwrap()),
            "http://[::1]:3773/mcp"
        );
    }
}
