//! Thread-bound `/mcp` credentials for the agents T3 Code launches
//! (`McpSessionRegistry.issue` and `ProviderSessionManager.prepareMcpSession`): each provider
//! session gets its own bearer, bound to its thread, carrying the MCP capabilities that thread's
//! agent may use. A provider adapter passes [`McpProviderSessionConfig`] to the agent as its MCP
//! server; `t3 mcp-token --thread` mints the same credential by hand.
//!
//! Only these credentials reach thread tools such as the device toolkit; an outside MCP client's
//! session never does.

use crate::auth::{Auth, THREAD_CREDENTIAL_TTL_MS, ThreadCredential};
use crate::config::ServerConfig;

/// What a provider session's credential is for.
pub struct CredentialRequest<'a> {
    pub thread_id: &'a str,
    pub provider_instance_id: &'a str,
    /// The thread's agent may use the preview (browser) tools.
    pub browser_tools: bool,
    /// Settings > Integrations > Devices lets agents use devices.
    pub device_tools: bool,
    /// The provider can hold a turn open for background work.
    pub background_wait: bool,
    /// A delegated child task.
    pub subagent: bool,
}

/// `McpProviderSessionConfig`: how the agent reaches `/mcp`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct McpProviderSessionConfig {
    pub environment_id: String,
    pub thread_id: String,
    pub provider_session_id: String,
    pub provider_instance_id: String,
    pub endpoint: String,
    pub authorization_header: String,
    pub capabilities: Vec<String>,
}

impl McpProviderSessionConfig {
    pub fn token(&self) -> &str {
        self.authorization_header
            .strip_prefix("Bearer ")
            .unwrap_or(&self.authorization_header)
    }
}

/// The capabilities `prepareMcpSession` gives a thread's credential.
pub fn capabilities(request: &CredentialRequest<'_>) -> Vec<String> {
    let mut capabilities = vec!["orchestration", "worktree", "pull-requests", "issues"];
    if request.browser_tools {
        capabilities.push("preview");
    }
    if request.device_tools {
        capabilities.push("device");
    }
    if request.background_wait {
        capabilities.push("background-wait");
    }
    capabilities.into_iter().map(str::to_owned).collect()
}

/// `http://<host>:<port>/mcp`, with a wildcard bind reached on loopback.
pub fn endpoint(config: &ServerConfig, port: u16) -> String {
    format!("{}{}", config.origin(port), super::MCP_PATH)
}

/// Issues a new credential. Revoke the thread's previous one first
/// ([`Auth::revoke_thread_credentials`]) when it replaces it, as `prepareMcpSession` does.
pub fn issue(
    auth: &Auth,
    environment_id: &str,
    endpoint: &str,
    request: &CredentialRequest<'_>,
) -> McpProviderSessionConfig {
    let issued_at_ms = crate::time::now_ms();
    let credential = ThreadCredential {
        provider_session_id: uuid::Uuid::new_v4().to_string(),
        thread_id: request.thread_id.to_owned(),
        provider_instance_id: request.provider_instance_id.to_owned(),
        capabilities: capabilities(request),
        subagent: request.subagent,
        issued_at_ms,
        expires_at_ms: issued_at_ms + THREAD_CREDENTIAL_TTL_MS,
    };
    let token = auth.issue_thread_credential(&credential);
    McpProviderSessionConfig {
        environment_id: environment_id.to_owned(),
        thread_id: credential.thread_id,
        provider_session_id: credential.provider_session_id,
        provider_instance_id: credential.provider_instance_id,
        endpoint: endpoint.to_owned(),
        authorization_header: format!("Bearer {token}"),
        capabilities: credential.capabilities,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn issues_a_thread_bound_credential_the_server_verifies() {
        let config = ServerConfig {
            mode: crate::config::Mode::Web,
            port: Some(3794),
            host: Some("0.0.0.0".into()),
            base_dir: "/tmp/home".into(),
            state_dir: "/tmp/home/userdata".into(),
            dev_url: None,
            dev_allowed_origins: vec![],
            cwd: "/".into(),
        };
        let auth = Auth::new(&config, 3794, "env-1", vec![7; 32]);
        let request = CredentialRequest {
            thread_id: "thread-1",
            provider_instance_id: "codex",
            browser_tools: false,
            device_tools: true,
            background_wait: true,
            subagent: false,
        };
        let endpoint = endpoint(&config, 3794);
        assert_eq!(endpoint, "http://127.0.0.1:3794/mcp");
        let issued = issue(&auth, "env-1", &endpoint, &request);
        assert_eq!(
            issued.capabilities,
            [
                "orchestration",
                "worktree",
                "pull-requests",
                "issues",
                "device",
                "background-wait"
            ]
        );
        assert!(issued.authorization_header.starts_with("Bearer "));
        let verified = auth.verify_thread_credential(issued.token()).unwrap();
        assert_eq!(verified.thread_id, "thread-1");
        assert_eq!(verified.provider_session_id, issued.provider_session_id);
        assert_eq!(verified.capabilities, issued.capabilities);
        // Each provider session gets its own credential.
        let again = issue(&auth, "env-1", &endpoint, &request);
        assert_ne!(again.provider_session_id, issued.provider_session_id);
        auth.revoke_thread_provider_session(&issued.provider_session_id);
        assert!(auth.verify_thread_credential(issued.token()).is_none());
        assert!(auth.verify_thread_credential(again.token()).is_some());
    }
}
