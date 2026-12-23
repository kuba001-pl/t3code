//! Thread-bound `/mcp` credentials for the agents T3 Code launches
//! (`McpSessionRegistry.issue` and `ProviderSessionManager.prepareMcpSession`): each provider
//! session gets its own bearer, bound to its thread, carrying the MCP capabilities that thread's
//! agent may use. A provider adapter passes [`McpProviderSessionConfig`] to the agent as its MCP
//! server; `t3 mcp-token --thread` mints the same credential by hand.
//!
//! Only these credentials reach thread tools such as the device toolkit; an outside MCP client's
//! session never does.

use super::registry::{Registry, ThreadCredential};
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
    /// The user's servers and skill switches (`tools`); empty means none.
    pub tools: McpTools,
}

/// `McpProviderSessionTools`: the user's tools for one thread, resolved when the session is
/// prepared. Adapters add the servers next to `t3-code` and hide the skills where they can.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct McpTools {
    /// Enabled servers as `{name, transport}`, secrets materialized and `${NAME}` expanded,
    /// sorted by name.
    pub servers: Vec<serde_json::Value>,
    /// Skill names hidden from the agent, sorted.
    pub disabled_skills: Vec<String>,
    /// Servers of the agent's own config the session skips, sorted.
    pub disabled_agent_mcp_servers: Vec<String>,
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
/// (`Registry::revoke_provider_session`) when it replaces it, as `prepareMcpSession` does.
pub fn issue(
    registry: &Registry,
    environment_id: &str,
    endpoint: &str,
    request: &CredentialRequest<'_>,
) -> McpProviderSessionConfig {
    let scope = scope(request);
    let token = registry.issue(scope.clone());
    config(scope, environment_id, endpoint, &token)
}

/// [`issue`] from another process (`t3 mcp-token --thread`): the running server adopts it.
pub fn stage(
    connection: &rusqlite::Connection,
    environment_id: &str,
    endpoint: &str,
    request: &CredentialRequest<'_>,
) -> rusqlite::Result<McpProviderSessionConfig> {
    stage_with(connection, environment_id, endpoint, request, None)
}

/// [`stage`] with the capabilities given outright.
pub fn stage_with(
    connection: &rusqlite::Connection,
    environment_id: &str,
    endpoint: &str,
    request: &CredentialRequest<'_>,
    capabilities: Option<Vec<String>>,
) -> rusqlite::Result<McpProviderSessionConfig> {
    let mut scope = scope(request);
    if let Some(capabilities) = capabilities {
        scope.capabilities = capabilities;
    }
    let token = Registry::stage(connection, &scope)?;
    Ok(config(scope, environment_id, endpoint, &token))
}

fn scope(request: &CredentialRequest<'_>) -> ThreadCredential {
    ThreadCredential {
        provider_session_id: uuid::Uuid::new_v4().to_string(),
        thread_id: request.thread_id.to_owned(),
        provider_instance_id: request.provider_instance_id.to_owned(),
        capabilities: capabilities(request),
        subagent: request.subagent,
        issued_at_ms: crate::time::now_ms(),
    }
}

fn config(
    scope: ThreadCredential,
    environment_id: &str,
    endpoint: &str,
    token: &str,
) -> McpProviderSessionConfig {
    McpProviderSessionConfig {
        environment_id: environment_id.to_owned(),
        thread_id: scope.thread_id,
        provider_session_id: scope.provider_session_id,
        provider_instance_id: scope.provider_instance_id,
        endpoint: endpoint.to_owned(),
        authorization_header: format!("Bearer {token}"),
        capabilities: scope.capabilities,
        tools: McpTools::default(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auth::Auth;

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
            observability: crate::observability::Observability::resolve(
                std::path::Path::new("/logs"),
                std::path::Path::new("/none"),
            )
            .unwrap(),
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
        let issued = issue(&auth.thread_credentials, "env-1", &endpoint, &request);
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
        let verified = auth.thread_credentials.resolve(issued.token()).unwrap();
        assert_eq!(verified.thread_id, "thread-1");
        assert_eq!(verified.provider_session_id, issued.provider_session_id);
        assert_eq!(verified.capabilities, issued.capabilities);
        // Each provider session gets its own credential.
        let again = issue(&auth.thread_credentials, "env-1", &endpoint, &request);
        assert_ne!(again.provider_session_id, issued.provider_session_id);
        auth.thread_credentials
            .revoke_provider_session(&issued.provider_session_id);
        assert!(auth.thread_credentials.resolve(issued.token()).is_none());
        assert!(auth.thread_credentials.resolve(again.token()).is_some());
    }
}
