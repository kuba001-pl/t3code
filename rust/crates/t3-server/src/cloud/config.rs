//! What a T3 Connect link leaves in the secret store (`cloud/config.ts`, `cloud/CliState.ts`), under
//! the names and in the shapes both servers read.

use std::io;

use serde_json::{Map, Value, json};

use crate::mcp_oauth::js_trim;
use crate::secrets::SecretStore;

pub const MINT_PUBLIC_KEY: &str = "cloud-mint-ed25519-public-key";
pub const RUNTIME_CONFIG: &str = "cloud-endpoint-runtime-config";
pub const CONFIRMED_ORIGIN: &str = "cloud-endpoint-confirmed-origin";
pub const LINKED_USER_ID: &str = "cloud-linked-user-id";
pub const RELAY_URL: &str = "cloud-relay-url";
pub const RELAY_ISSUER: &str = "cloud-relay-issuer";
pub const ENVIRONMENT_CREDENTIAL: &str = "cloud-relay-environment-credential";
pub const PUBLISH_AGENT_ACTIVITY: &str = "cloud-publish-agent-activity";
pub const HOLD_WEBHOOKS: &str = "cloud-hold-webhooks-while-offline";
pub const LINK_REVOKED: &str = "cloud-link-revoked";
const DESIRED_LINK: &str = "cloud-cli-desired-link";

pub const CLOUDFLARE_TUNNEL: &str = "cloudflare_tunnel";

/// `TrimmedNonEmptyString`.
pub fn text(value: &Value) -> Option<String> {
    value
        .as_str()
        .map(js_trim)
        .filter(|text| !text.is_empty())
        .map(str::to_owned)
}

/// `Schema.optional(TrimmedNonEmptyString)`: `None` when the field is there and not one.
fn optional_text(object: &Map<String, Value>, name: &str) -> Option<Option<String>> {
    match object.get(name) {
        None => Some(None),
        Some(value) => text(value).map(Some),
    }
}

/// `RelayManagedEndpointProviderKind`.
pub fn provider_kind(value: &Value) -> Option<&str> {
    value
        .as_str()
        .filter(|kind| matches!(*kind, "manual" | CLOUDFLARE_TUNNEL | "t3_relay"))
}

/// `RelayManagedEndpointRuntimeConfig`. It holds the tunnel's token, so it has no `Debug`.
#[derive(Clone, PartialEq, Eq)]
pub struct RuntimeConfig {
    pub provider_kind: String,
    pub connector_token: String,
    pub tunnel_id: Option<String>,
    pub tunnel_name: Option<String>,
}

impl RuntimeConfig {
    pub fn decode(value: &Value) -> Option<Self> {
        let object = value.as_object()?;
        Some(Self {
            provider_kind: provider_kind(object.get("providerKind")?)?.to_owned(),
            connector_token: text(object.get("connectorToken")?)?,
            tunnel_id: optional_text(object, "tunnelId")?,
            tunnel_name: optional_text(object, "tunnelName")?,
        })
    }

    pub fn parse(bytes: &[u8]) -> Option<Self> {
        Self::decode(&serde_json::from_slice(bytes).ok()?)
    }

    pub fn is_tunnel(&self) -> bool {
        self.provider_kind == CLOUDFLARE_TUNNEL
    }

    /// `tunnelId` and `tunnelName`, where there are any.
    pub fn add_tunnel(&self, object: &mut Value) {
        for (name, value) in [
            ("tunnelId", &self.tunnel_id),
            ("tunnelName", &self.tunnel_name),
        ] {
            if let Some(value) = value {
                object[name] = json!(value);
            }
        }
    }

    pub fn encode(&self) -> Value {
        let mut encoded = json!({
            "providerKind": self.provider_kind,
            "connectorToken": self.connector_token,
        });
        self.add_tunnel(&mut encoded);
        encoded
    }
}

/// `RelayManagedEndpointOrigin`: where on this machine the tunnel leads.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Origin {
    pub host: String,
    pub port: u16,
}

impl Origin {
    pub fn decode(value: &Value) -> Option<Self> {
        let port = value.get("localHttpPort")?.as_f64()?;
        let port = (port.fract() == 0.0 && (1.0..=65_535.0).contains(&port)).then_some(port)?;
        Some(Self {
            host: text(value.get("localHttpHost")?)?,
            port: port as u16,
        })
    }

    pub fn encode(&self) -> Value {
        json!({"localHttpHost": self.host, "localHttpPort": self.port})
    }

    /// `parseManagedEndpointLocalOrigin().httpBaseUrl`.
    pub fn http(&self) -> String {
        self.url("http", 80)
    }

    pub fn ws(&self) -> String {
        self.url("ws", 80)
    }

    fn url(&self, scheme: &str, default: u16) -> String {
        if self.port == default {
            format!("{scheme}://{}", self.host)
        } else {
            format!("{scheme}://{}:{}", self.host, self.port)
        }
    }
}

/// `ManagedEndpointConfirmedOrigin`: the relay said this tunnel leads to this origin.
pub fn confirmed_origin(config: &RuntimeConfig, origin: &Origin) -> Vec<u8> {
    json!({"config": config.encode(), "origin": origin.encode()})
        .to_string()
        .into_bytes()
}

pub fn parse_confirmed_origin(bytes: &[u8]) -> Option<(RuntimeConfig, Origin)> {
    let marker: Value = serde_json::from_slice(bytes).ok()?;
    Some((
        RuntimeConfig::decode(marker.get("config")?)?,
        Origin::decode(marker.get("origin")?)?,
    ))
}

impl SecretStore {
    /// A secret that holds text.
    pub fn text(&self, name: &str) -> io::Result<Option<String>> {
        let bytes = self.get(name)?;
        Ok(bytes.map(|bytes| String::from_utf8_lossy(&bytes).into_owned()))
    }

    fn filled(&self, name: &str) -> Option<String> {
        self.text(name)
            .ok()
            .flatten()
            .filter(|text| !text.is_empty())
    }
}

/// `readRelayConnection`: the relay's address and this environment's credential for it.
pub fn relay_connection(secrets: &SecretStore) -> Option<(String, String)> {
    secrets
        .filled(RELAY_URL)
        .zip(secrets.filled(ENVIRONMENT_CREDENTIAL))
}

/// `readAgentActivityPublishingActive`: the gate each publish passes, which the descriptor shows.
pub fn publishing_active(secrets: &SecretStore) -> bool {
    secrets.filled(PUBLISH_AGENT_ACTIVITY).as_deref() == Some("true")
        && relay_connection(secrets).is_some()
}

/// `CliDesiredLinkMode`: what `t3 connect` asked for, which the server brings about.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LinkMode {
    Managed,
    PublishOnly,
}

/// The link the command line wants, if it wants one.
pub fn desired_link(secrets: &SecretStore) -> io::Result<Option<LinkMode>> {
    Ok(secrets.get(DESIRED_LINK)?.map(|mode| match &mode[..] {
        b"publish_only" => LinkMode::PublishOnly,
        _ => LinkMode::Managed,
    }))
}

pub fn set_desired_link(secrets: &SecretStore, mode: Option<LinkMode>) -> io::Result<()> {
    match mode {
        Some(LinkMode::Managed) => secrets.set(DESIRED_LINK, b"managed"),
        Some(LinkMode::PublishOnly) => secrets.set(DESIRED_LINK, b"publish_only"),
        None => secrets.remove(DESIRED_LINK),
    }
}

/// `dropRevokedCloudLink`: forgets a link the relay no longer accepts; whether there was one.
pub fn drop_revoked_link(secrets: &SecretStore) -> io::Result<bool> {
    if secrets.get(LINK_REVOKED)?.is_none() {
        return Ok(false);
    }
    // The mark goes last, so after a failed removal the next attempt still finds it.
    remove_all(
        secrets,
        &[
            LINKED_USER_ID,
            ENVIRONMENT_CREDENTIAL,
            MINT_PUBLIC_KEY,
            RUNTIME_CONFIG,
            CONFIRMED_ORIGIN,
        ],
    )?;
    secrets.remove(LINK_REVOKED)?;
    Ok(true)
}

/// Everything a link stored, except what the command line wants.
pub fn remove_link(secrets: &SecretStore) -> io::Result<()> {
    remove_all(
        secrets,
        &[
            LINKED_USER_ID,
            RELAY_URL,
            RELAY_ISSUER,
            ENVIRONMENT_CREDENTIAL,
            MINT_PUBLIC_KEY,
            RUNTIME_CONFIG,
            CONFIRMED_ORIGIN,
            PUBLISH_AGENT_ACTIVITY,
            HOLD_WEBHOOKS,
            LINK_REVOKED,
        ],
    )
}

/// Removes every name it can and reports the first failure.
fn remove_all(secrets: &SecretStore, names: &[&str]) -> io::Result<()> {
    let mut all = Ok(());
    for name in names {
        let removed = secrets.remove(name);
        all = all.and(removed);
    }
    all
}
