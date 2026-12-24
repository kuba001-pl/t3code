//! T3 Connect (`apps/server/src/cloud`): this environment's link to the relay, the keys and
//! proofs of that link, and the managed tunnel behind it.

pub mod always_on;
pub mod awareness;
pub mod cli_token;
pub mod config;
mod connector;
pub mod host_request;
pub mod http;
pub mod jwt;
pub mod keys;
pub(crate) mod ledger;
pub mod link;
pub mod public_config;
pub mod reachability;
pub mod relay;
pub mod runtime;
mod selection_lock;
pub mod startup;

use std::io;
use std::net::{IpAddr, SocketAddr};
use std::sync::{Arc, OnceLock};

use serde_json::Value;

use crate::config::ServerConfig;
use crate::host::managed_policy;
use crate::host::relay_client::RelayClient;
use crate::secrets::SecretStore;
use config::Origin;
use keys::EnvironmentKey;
use relay::RelayError;
use runtime::{Runtime, RuntimeStatus};

/// `CloudLinkError` and what else a T3 Connect operation can end in.
#[derive(Debug, thiserror::Error)]
pub enum ConnectError {
    #[error("{0}")]
    BadRequest(&'static str),
    #[error("{0}")]
    Unauthorized(&'static str),
    #[error("{0}")]
    Conflict(&'static str),
    /// `ManagedPolicyRefusedError`.
    #[error("{0}")]
    Policy(String),
    #[error("{message}")]
    Unavailable {
        message: &'static str,
        status: RuntimeStatus,
    },
    #[error("{message}")]
    Internal {
        message: &'static str,
        cause: Option<String>,
    },
    #[error("{}", .0.message)]
    Relay(RelayError),
    #[error("{0}")]
    Token(#[from] cli_token::TokenError),
    #[error("{0}")]
    Secret(#[from] io::Error),
}

impl ConnectError {
    pub fn internal(message: &'static str) -> Self {
        Self::Internal {
            message,
            cause: None,
        }
    }

    /// Names what a failed read or write of a secret stood in the way of.
    pub fn during(self, message: &'static str) -> Self {
        match self {
            Self::Secret(error) => Self::Internal {
                message,
                cause: Some(error.to_string()),
            },
            other => other,
        }
    }

    /// `shouldRetryCloudLink`: another try may end better.
    pub fn is_retryable(&self) -> bool {
        match self {
            Self::BadRequest(_) | Self::Unauthorized(_) | Self::Conflict(_) => false,
            Self::Relay(error) => error.rejection == relay::Rejection::Unavailable,
            Self::Token(error) => !error.requires_login(),
            _ => true,
        }
    }

    pub fn is_unavailable_endpoint(&self) -> bool {
        matches!(self, Self::Unavailable { .. })
    }
}

impl From<RelayError> for ConnectError {
    fn from(error: RelayError) -> Self {
        Self::Relay(error)
    }
}

/// T3 Connect of one server.
pub struct Connect {
    pub secrets: Arc<SecretStore>,
    key: OnceLock<EnvironmentKey>,
    pub client: Arc<RelayClient>,
    pub runtime: Runtime,
    pub reachability: reachability::Reachability,
    pub awareness: awareness::Awareness,
    pub http: reqwest::Client,
    /// Refuses redirects.
    strict_http: reqwest::Client,
    pub tokens: cli_token::TokenManager,
    /// Where this server listens, as the tunnel on this machine reaches it.
    origin: Origin,
    preferences: tokio::sync::Mutex<()>,
    allowed: bool,
}

/// `loopbackUrlHostForAddress`, as a URL shows it.
fn loopback_origin(address: SocketAddr) -> Origin {
    let host = match address.ip() {
        ip if ip.is_unspecified() => "127.0.0.1".to_owned(),
        IpAddr::V4(ip) => ip.to_string(),
        IpAddr::V6(ip) => format!("[{ip}]"),
    };
    Origin {
        host,
        port: address.port(),
    }
}

impl Connect {
    pub fn new(config: &ServerConfig, address: SocketAddr) -> Self {
        let secrets = Arc::new(SecretStore::new(config.secrets_dir()));
        let client = Arc::new(RelayClient::new(&config.base_dir));
        let allowed = managed_policy::current()
            .is_none_or(|policy| managed_policy::allows_connect(&policy.document));
        let http = relay::client(true);
        Self {
            runtime: Runtime::new(
                config.state_dir.clone(),
                config.logs_dir().join("relay-client.ndjson"),
                secrets.clone(),
                client.clone(),
                allowed,
            ),
            key: OnceLock::new(),
            client,
            reachability: reachability::Reachability::default(),
            awareness: awareness::Awareness::default(),
            tokens: cli_token::TokenManager::new(secrets.clone(), http.clone()),
            http,
            strict_http: relay::client(false),
            secrets,
            origin: loopback_origin(address),
            preferences: tokio::sync::Mutex::default(),
            allowed,
        }
    }

    /// The environment's key, made on its first use.
    pub fn key(&self) -> io::Result<&EnvironmentKey> {
        if let Some(key) = self.key.get() {
            return Ok(key);
        }
        let key = EnvironmentKey::load_or_create(&self.secrets)?;
        Ok(self.key.get_or_init(|| key))
    }

    /// Off by a managed policy.
    pub fn is_allowed(&self) -> bool {
        self.allowed
    }

    pub fn check_allowed(&self) -> Result<(), ConnectError> {
        let Some(policy) = managed_policy::current().filter(|_| !self.allowed) else {
            return Ok(());
        };
        Err(ConnectError::Policy(managed_policy::refused(
            &policy.document,
            "T3 Connect",
            None,
        )))
    }
}

/// `RelayOkResponse`.
fn ok_response(body: &Value) -> Option<bool> {
    body.get("ok")?.as_bool()
}

fn sleep_jitter(delay: std::time::Duration) -> std::time::Duration {
    let mut byte = [0u8; 2];
    // Without randomness the delay is only less spread out.
    let _ = getrandom::fill(&mut byte);
    delay.mul_f64(0.8 + 0.4 * f64::from(u16::from_le_bytes(byte)) / f64::from(u16::MAX))
}
