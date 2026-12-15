//! `t3 mcp-token`: a bearer token for `/mcp` on the server running on a T3 home.
//!
//! - Without `--thread`: an MCP-client session (subject `mcp-client`, the "operate" access level:
//!   `orchestration:read` and `orchestration:operate`), as an outside client gets. Like `t3 pair`,
//!   it writes straight into the home's `statev2.sqlite`.
//! - With `--thread <id>`: the thread credential a launched agent in that thread gets
//!   ([`super::sessions`]), with the thread tools (devices) that come with it. The running server
//!   adopts it on first use ([`super::registry`]); like the agents' own, it ends after a day
//!   idle or when that server restarts.

use crate::auth::{Auth, ClientMetadata, MCP_CLIENT_SUBJECT, SessionMethod};
use crate::config::{ServeFlags, ServerConfig};
use crate::secrets::SecretStore;

use super::sessions::{self, CredentialRequest};

/// The provider instance a hand-minted thread credential names.
const PROVIDER_INSTANCE: &str = "t3-mcp-token";

/// A hand-minted thread credential's shape, for reproducing what a given provider session gets.
#[derive(Default)]
pub struct ThreadOptions {
    /// `McpCapability` names, replacing the defaults (everything but `background-wait`).
    pub capabilities: Option<Vec<String>>,
    pub provider_instance: Option<String>,
    pub subagent: bool,
    /// An outside client's approved runtime mode (`--access`); `read-only` drops operate.
    pub access: Option<String>,
}

pub fn run(
    base_dir: Option<String>,
    label: Option<String>,
    thread: Option<String>,
) -> Result<String, String> {
    run_with(base_dir, label, thread, ThreadOptions::default())
}

pub fn run_with(
    base_dir: Option<String>,
    label: Option<String>,
    thread: Option<String>,
    options: ThreadOptions,
) -> Result<String, String> {
    let config = ServerConfig::resolve(ServeFlags {
        base_dir,
        ..ServeFlags::default()
    })
    .map_err(|e| e.to_string())?;
    let db = config.db_path();
    if !db.exists() {
        return Err(format!("no T3 database at {}", db.display()));
    }
    let key = SecretStore::new(config.secrets_dir())
        .get_or_create_random("server-signing-key", 32)
        .map_err(|e| format!("read the signing key: {e}"))?;
    let environment_id = crate::environment::load_or_create_environment_id(&config.state_dir)
        .map_err(|e| format!("read environment-id: {e}"))?;
    let auth = Auth::new(&config, 0, &environment_id, key);
    let connection = rusqlite::Connection::open(&db).map_err(|e| e.to_string())?;
    connection
        .execute_batch("PRAGMA busy_timeout = 5000;")
        .map_err(|e| e.to_string())?;
    if let Some(thread) = thread.map(|t| t.trim().to_owned()) {
        if thread.is_empty() {
            return Err("--thread needs a thread id".into());
        }
        let request = CredentialRequest {
            thread_id: &thread,
            provider_instance_id: options
                .provider_instance
                .as_deref()
                .unwrap_or(PROVIDER_INSTANCE),
            browser_tools: true,
            device_tools: true,
            background_wait: false,
            subagent: options.subagent,
        };
        let endpoint = sessions::endpoint(&config, config.port.unwrap_or(0));
        let staged = sessions::stage_with(
            &connection,
            &environment_id,
            &endpoint,
            &request,
            options.capabilities,
        )
        .map_err(|e| e.to_string())?;
        return Ok(staged.token().to_owned());
    }
    let client = ClientMetadata {
        label: Some(label.unwrap_or_else(|| "t3 mcp-token".into())),
        ..ClientMetadata::default()
    };
    let read_only = options.access.as_deref() == Some("read-only");
    let scopes: Vec<String> = if read_only {
        vec!["orchestration:read".into()]
    } else {
        vec!["orchestration:read".into(), "orchestration:operate".into()]
    };
    auth.issue_session_with_ceiling(
        &connection,
        MCP_CLIENT_SUBJECT,
        &scopes,
        SessionMethod::Bearer,
        &client,
        options.access.as_deref().filter(|_| !read_only),
    )
    .map(|issued| issued.token)
    .map_err(|e| e.to_string())
}
