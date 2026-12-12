//! `t3 mcp-token`: issues an MCP-client session (subject `mcp-client`, the "operate" access level:
//! `orchestration:read` and `orchestration:operate`) for the server running on a T3 home and
//! prints its bearer token, so an agent or script can call `/mcp` without the OAuth flow.
//! Like `t3 pair`, it writes straight into the home's `statev2.sqlite`.

use crate::auth::{Auth, ClientMetadata, MCP_CLIENT_SUBJECT, SessionMethod};
use crate::config::{ServeFlags, ServerConfig};
use crate::secrets::SecretStore;

pub fn run(base_dir: Option<String>, label: Option<String>) -> Result<String, String> {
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
    let client = ClientMetadata {
        label: Some(label.unwrap_or_else(|| "t3 mcp-token".into())),
        ..ClientMetadata::default()
    };
    let scopes = ["orchestration:read", "orchestration:operate"].map(str::to_owned);
    auth.issue_session(
        &connection,
        MCP_CLIENT_SUBJECT,
        &scopes,
        SessionMethod::Bearer,
        &client,
    )
    .map(|issued| issued.token)
    .map_err(|e| e.to_string())
}
