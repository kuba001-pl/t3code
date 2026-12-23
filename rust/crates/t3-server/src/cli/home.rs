//! The T3 home a command works on.

use std::sync::Arc;

use crate::auth::Auth;
use crate::config::{ServeFlags, ServerConfig};
use crate::host::managed_policy;
use crate::persistence::Db;
use crate::secrets::SecretStore;

use super::Failure;
use super::parser::Args;

/// `resolveCliAuthConfig` from `--base-dir` and, where a command has it, `--dev-url`.
pub fn config(args: &Args) -> Result<ServerConfig, Failure> {
    Ok(ServerConfig::resolve(ServeFlags {
        base_dir: args.owned("base-dir"),
        dev_url: args
            .declares("dev-url")
            .then(|| args.owned("dev-url"))
            .flatten(),
        ..ServeFlags::default()
    })?)
}

/// A home's state, opened for a command.
pub struct Home {
    pub config: ServerConfig,
    pub db: Arc<Db>,
    pub auth: Auth,
}

impl Home {
    pub fn open(config: ServerConfig) -> Result<Self, Failure> {
        let policy = managed_policy::load(&managed_policy::path())
            .map_err(|message| Failure::error("ManagedPolicyFileError", message))?;
        managed_policy::install(policy);
        config
            .prepare_directories()
            .map_err(|error| Failure::error("PlatformError", error))?;
        let db = Db::open(&config.db_path()).map_err(|error| Failure::error("SqlError", error))?;
        let auth = sign_with(&config)?;
        Ok(Self {
            config,
            db: Arc::new(db),
            auth,
        })
    }
    /// The home as a server would hold it, with none running.
    pub fn offline_state(&self) -> Result<crate::SharedState, Failure> {
        let auth = sign_with(&self.config)?;
        crate::server::offline_state(self.config.clone(), self.db.clone(), auth)
            .map_err(|error| Failure::error("PlatformError", error))
    }
}

/// The home's sessions, under its own signing key.
fn sign_with(config: &ServerConfig) -> Result<Auth, Failure> {
    let key = SecretStore::new(config.secrets_dir())
        .get_or_create_random("server-signing-key", 32)
        .map_err(|error| Failure::error("SecretStoreError", error))?;
    let environment = crate::environment::load_or_create_environment_id(&config.state_dir)
        .map_err(|error| Failure::error("PlatformError", error))?;
    Ok(Auth::new(
        config,
        config.port.unwrap_or(0),
        &environment,
        key,
    ))
}
