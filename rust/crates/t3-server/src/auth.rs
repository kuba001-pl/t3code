//! Environment auth, interoperable with the Node server's rows and tokens
//! (`apps/server/src/auth/*`, `apps/server/src/persistence/Auth*.ts`).
//!
//! Tokens are `base64url(claims JSON).base64url(HMAC-SHA256(key, <that base64url string>))`,
//! unpadded, keyed by `secrets/server-signing-key.bin`. Sessions live in `auth_sessions`, one-time
//! pairing credentials in `auth_pairing_links`. A token issued by either server verifies on the
//! other. A DPoP-bound token (`jkt`) only counts with a proof from its key ([`crate::dpop`]).

use std::collections::HashMap;

use axum::http::HeaderMap;
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use hmac::{Hmac, Mac};
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::config::{Mode, ServerConfig};
use crate::dpop::{self, DpopFailure, Proof};
use crate::secrets::SecretStore;
use crate::settings_redaction::SettingsClient;
use crate::time;

pub const SESSION_TTL_MS: i64 = 30 * 24 * 60 * 60 * 1000;
/// `RENEWABLE_ACCESS_TOKEN_TTL`: a stolen key-bound token is short-lived, and its session renews.
const DPOP_TOKEN_TTL_MS: i64 = 60 * 60 * 1000;
/// `PAIRING_LINK_SUBJECT`.
/// The subject of sessions the desktop app opened on the server it started.
const DESKTOP_SUBJECT: &str = "desktop-bootstrap";
pub const PAIRING_LINK_SUBJECT: &str = "one-time-token";
pub const CLOUD_CONNECT_SUBJECT: &str = "cloud-connect";
pub const WEBSOCKET_TICKET_TTL_MS: i64 = 5 * 60 * 1000;
pub const PAIRING_TTL_MS: i64 = 5 * 60 * 1000;
pub const DEV_STARTUP_PAIRING_TTL_MS: i64 = 24 * 60 * 60 * 1000;

pub const PAIRING_CODE_ALPHABET: &[u8; 32] = b"23456789ABCDEFGHJKLMNPQRSTUVWXYZ";
const PAIRING_CODE_LENGTH: usize = 12;

/// `AuthStandardClientScopes` in contract order (`packages/contracts/src/auth.ts:156-173`).
pub const STANDARD_SCOPES: [&str; 16] = [
    "orchestration:read",
    "orchestration:operate",
    "settings:write",
    "providers:manage",
    "environment:maintain",
    "preview:operate",
    "diagnostics:read",
    "terminal:read",
    "terminal:operate",
    "source-control:write",
    "filesystem:read",
    "filesystem:write",
    "relay:read",
    "access:read",
    "access:write",
    "relay:write",
];

/// Grantable scopes (every scope but the legacy `review:write`).
const GRANT_SCOPES: [&str; 17] = [
    "orchestration:read",
    "orchestration:operate",
    "settings:write",
    "providers:manage",
    "environment:maintain",
    "preview:operate",
    "diagnostics:read",
    "terminal:read",
    "terminal:operate",
    "source-control:write",
    "filesystem:read",
    "filesystem:write",
    "relay:read",
    "access:read",
    "access:write",
    "relay:write",
    "relay:configure",
];

const LEGACY_SCOPES: [&str; 8] = [
    "orchestration:read",
    "orchestration:operate",
    "terminal:operate",
    "review:write",
    "access:read",
    "access:write",
    "relay:read",
    "relay:write",
];

pub fn administrative_scopes() -> Vec<String> {
    STANDARD_SCOPES
        .iter()
        .copied()
        .chain(["relay:configure"])
        .map(str::to_owned)
        .collect()
}

pub fn standard_scopes() -> Vec<String> {
    STANDARD_SCOPES.iter().copied().map(str::to_owned).collect()
}

pub fn is_grant_scope(scope: &str) -> bool {
    GRANT_SCOPES.contains(&scope)
}

/// The legacy scope old clients know for a required permission (`authScopeRequiredResponse`).
pub fn legacy_parent(scope: &str) -> &str {
    match scope {
        "filesystem:read" | "diagnostics:read" => "orchestration:read",
        "settings:write"
        | "providers:manage"
        | "environment:maintain"
        | "preview:operate"
        | "source-control:write"
        | "filesystem:write" => "orchestration:operate",
        "terminal:read" => "terminal:operate",
        "relay:configure" => "relay:write",
        other => other,
    }
}

/// `authScopeResponse`: `scopes` is the legacy subset old clients decode; `permissions` is exact.
pub fn scope_response(scopes: &[String]) -> (Vec<String>, Vec<String>) {
    let legacy = scopes
        .iter()
        .filter(|scope| LEGACY_SCOPES.contains(&scope.as_str()))
        .cloned()
        .collect();
    (legacy, scopes.to_vec())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionMethod {
    BrowserCookie,
    Bearer,
    Dpop,
}

impl SessionMethod {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::BrowserCookie => "browser-session-cookie",
            Self::Bearer => "bearer-access-token",
            Self::Dpop => "dpop-access-token",
        }
    }
}

/// `otherSessionRevocations`: bumped by each "revoke all others", so an MCP sign-in approved
/// before one can't be exchanged for a session after it.
pub static OTHER_SESSION_REVOCATIONS: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);

/// The subject of MCP-client and peer-link sessions (`MCP_CLIENT_SUBJECT`).
pub const MCP_CLIENT_SUBJECT: &str = "mcp-client";

/// The route a client's uploads take, which decides how large a file may be.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum UploadRoute {
    /// Another machine or a tunnel: the usual cap.
    #[default]
    Capped,
    /// This machine, or Tailscale through a proxy (`isDirectRouteRequest`).
    Direct,
    /// A Tailscale peer with nothing in between (`isTailscalePeerRequest`).
    Tailscale,
}

#[derive(Debug, Clone)]
pub struct Session {
    pub session_id: String,
    pub subject: String,
    pub scopes: Vec<String>,
    pub method: String,
    pub expires_at_ms: i64,
    /// What the socket's client can decode; set by `/ws` from `clientCapabilities`.
    pub settings_client: SettingsClient,
    /// The socket's RPC client id (Effect RPC's per-connection `client.id`); set by `/ws`.
    pub rpc_client_id: u64,
    /// How the socket reached this server; set by `/ws`.
    pub upload_route: UploadRoute,
    /// The thumbprint of the DPoP key the credential is bound to.
    pub proof_key: Option<String>,
}

impl Session {
    pub fn has_scope(&self, scope: &str) -> bool {
        self.scopes.iter().any(|held| held == scope)
    }
}

/// Why a presented credential failed (`EnvironmentAuthInvalidError`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CredentialFailure {
    Missing,
    Invalid,
    Expired,
    Revoked,
    Dpop(DpopFailure),
    /// The credential could not be checked, which says nothing about it.
    Unavailable,
}

impl CredentialFailure {
    pub fn body(self) -> Value {
        let reason = if self == Self::Missing {
            "missing_credential"
        } else {
            "invalid_credential"
        };
        let mut body = json!({
            "_tag": "EnvironmentAuthInvalidError",
            "code": "auth_invalid",
            "reason": reason,
        });
        match self {
            Self::Expired => body["credentialFailureReason"] = json!("session_expired"),
            Self::Revoked => body["credentialFailureReason"] = json!("session_revoked"),
            Self::Dpop(reason) => body["dpopFailureReason"] = json!(reason.as_str()),
            _ => {}
        }
        body["traceId"] = json!(trace_id());
        body
    }
}

/// Effect's trace ids are 32 hex characters.
pub fn trace_id() -> String {
    uuid::Uuid::new_v4().simple().to_string()
}

#[derive(Debug, Clone, Default)]
pub struct ClientMetadata {
    pub label: Option<String>,
    pub ip_address: Option<String>,
    pub user_agent: Option<String>,
    pub device_type: Option<String>,
    pub os: Option<String>,
    pub browser: Option<String>,
}

impl ClientMetadata {
    /// `AuthClientMetadata`.
    fn encode(&self) -> Value {
        let mut encoded = json!({});
        for (name, value) in [
            ("label", self.label.as_deref()),
            ("ipAddress", self.ip_address.as_deref()),
            ("userAgent", self.user_agent.as_deref()),
            (
                "deviceType",
                Some(self.device_type.as_deref().unwrap_or("unknown")),
            ),
            ("os", self.os.as_deref()),
            ("browser", self.browser.as_deref()),
        ] {
            if let Some(value) = value {
                encoded[name] = json!(value);
            }
        }
        encoded
    }
}

pub struct IssuedSession {
    pub token: String,
    pub session_id: String,
    pub expires_at_ms: i64,
}

pub struct PairingLink {
    pub id: String,
    pub credential: String,
    pub expires_at_ms: i64,
}

pub struct PairingGrant {
    pub scopes: Vec<String>,
    pub subject: String,
    pub label: Option<String>,
    /// From the desktop app that started this server: its new session replaces its old ones.
    pub desktop: bool,
}

#[derive(Debug, PartialEq, Eq)]
pub enum ConsumeFailure {
    Invalid,
    ScopeNotGranted,
    /// A T3 Connect credential whose device this environment has not approved yet.
    ApprovalPending {
        pairing_link_id: String,
    },
}

/// What [`Auth::issue`] puts in a session.
pub struct NewSession<'a> {
    pub subject: &'a str,
    pub scopes: &'a [String],
    pub method: SessionMethod,
    pub client: &'a ClientMetadata,
    pub runtime_mode_ceiling: Option<&'a str>,
    pub peer_link: bool,
    pub proof_key: Option<&'a str>,
    /// How long it lasts; its kind's usual term when unset.
    pub ttl_ms: Option<i64>,
}

pub struct Auth {
    key: Vec<u8>,
    pub cookie_name: String,
    legacy_cookie_name: Option<&'static str>,
    pub descriptor: Value,
    trusted_origins: Vec<String>,
    desktop: Option<crate::bootstrap::DesktopLaunch>,
    /// `McpSessionRegistry`: launched agents' thread-bound `/mcp` credentials.
    pub thread_credentials: std::sync::Arc<crate::mcp::registry::Registry>,
    /// Bumped when pairing links or sessions change, for `subscribeAuthAccess`.
    pub access_changes: tokio::sync::watch::Sender<u64>,
    secrets: SecretStore,
    /// `latestSessionByProofKey`: the newest session per DPoP key, which a live socket moves to
    /// when its own session runs out.
    latest_by_proof_key: std::sync::Mutex<HashMap<String, String>>,
}

type HmacSha256 = Hmac<Sha256>;

fn sha256_hex(input: &str) -> String {
    Sha256::digest(input.as_bytes())
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

impl Auth {
    pub fn new(config: &ServerConfig, port: u16, environment_id: &str, key: Vec<u8>) -> Self {
        let remote = !config.is_loopback();
        let policy = match (remote, config.mode) {
            (true, _) => "remote-reachable",
            (false, Mode::Desktop) => "desktop-managed-local",
            (false, Mode::Web) => "loopback-browser",
        };
        let bootstrap_methods = match (config.mode, remote) {
            (Mode::Desktop, false) => json!(["desktop-bootstrap"]),
            (Mode::Desktop, true) => json!(["desktop-bootstrap", "one-time-token"]),
            (Mode::Web, _) => json!(["one-time-token"]),
        };
        // `auth/utils.ts:23-59`.
        let (cookie_name, legacy_cookie_name) = match config.mode {
            Mode::Desktop => (format!("t3_session_{port}"), None),
            Mode::Web if remote && !config.is_dev() => (
                format!("t3_session_{}", &sha256_hex(environment_id)[..12]),
                Some("t3_session"),
            ),
            Mode::Web => (
                format!(
                    "t3_session_{port}_{}",
                    &sha256_hex(&config.state_dir.display().to_string())[..12]
                ),
                None,
            ),
        };
        let descriptor = json!({
            "policy": policy,
            "bootstrapMethods": bootstrap_methods,
            "sessionMethods": [
                SessionMethod::BrowserCookie.as_str(),
                SessionMethod::Bearer.as_str(),
                SessionMethod::Dpop.as_str(),
            ],
            "sessionCookieName": cookie_name,
            "serverUpdateScope": "environment:maintain",
        });
        let mut trusted_origins = vec!["t3code://app".to_owned(), "t3code-dev://app".to_owned()];
        if let Some(origin) = config.dev_url.as_deref().and_then(url_origin) {
            trusted_origins.push(origin);
        }
        trusted_origins.extend(config.dev_allowed_origins.iter().cloned());
        Self {
            key,
            cookie_name,
            legacy_cookie_name,
            descriptor,
            trusted_origins,
            desktop: config.desktop.clone(),
            thread_credentials: std::sync::Arc::default(),
            access_changes: tokio::sync::watch::Sender::new(0),
            secrets: SecretStore::new(config.secrets_dir()),
            latest_by_proof_key: std::sync::Mutex::default(),
        }
    }

    /// `renewPeerLinkSession`: moves a link session's end out to a full term when this use finds
    /// it a day or more short; `None` when the session ended meanwhile.
    pub fn renew_peer_link(
        connection: &Connection,
        session_id: &str,
        expires_at: i64,
    ) -> rusqlite::Result<Option<i64>> {
        const STEP_MS: i64 = 24 * 60 * 60 * 1000;
        let now = time::now_ms();
        let renewed = now + 30 * STEP_MS;
        if renewed - expires_at < STEP_MS {
            return Ok(Some(expires_at));
        }
        // The step is checked again here, so of two uses that read the same end one writes.
        let extended = connection.execute(
            "UPDATE auth_sessions SET expires_at = ?1
             WHERE session_id = ?2 AND revoked_at IS NULL AND expires_at > ?3
               AND expires_at <= ?4",
            params![
                time::format_iso(renewed),
                session_id,
                time::format_iso(now),
                time::format_iso(renewed - STEP_MS),
            ],
        )?;
        if extended > 0 {
            return Ok(Some(renewed));
        }
        let current: Option<String> = connection
            .query_row(
                "SELECT expires_at FROM auth_sessions
                 WHERE session_id = ?1 AND revoked_at IS NULL AND expires_at > ?2",
                params![session_id, time::format_iso(now)],
                |row| row.get(0),
            )
            .optional()?;
        Ok(current.and_then(|at| time::parse_iso(&at)))
    }

    /// A signed token's claims (`rtc`, `plk`...), if its signature holds.
    pub fn token_claims(&self, token: &str) -> Option<Value> {
        self.decode_token(token)
    }

    pub fn trusted_origins(&self) -> &[String] {
        &self.trusted_origins
    }

    fn sign(&self, payload: &str) -> String {
        let mut mac = HmacSha256::new_from_slice(&self.key).expect("HMAC takes any key length");
        mac.update(payload.as_bytes());
        URL_SAFE_NO_PAD.encode(mac.finalize().into_bytes())
    }

    fn encode_token(&self, claims: &Value) -> String {
        let payload = URL_SAFE_NO_PAD.encode(claims.to_string());
        let signature = self.sign(&payload);
        format!("{payload}.{signature}")
    }

    /// Splits and verifies a signed token, returning its claims.
    fn decode_token(&self, token: &str) -> Option<Value> {
        let mut parts = token.split('.');
        let (payload, signature) = (parts.next()?, parts.next()?);
        if parts.next().is_some() || payload.is_empty() || signature.is_empty() {
            return None;
        }
        let tag = URL_SAFE_NO_PAD.decode(signature).ok()?;
        if URL_SAFE_NO_PAD.encode(&tag) != signature {
            return None;
        }
        let mut mac = HmacSha256::new_from_slice(&self.key).expect("HMAC takes any key length");
        mac.update(payload.as_bytes());
        mac.verify_slice(&tag).ok()?;
        serde_json::from_slice(&URL_SAFE_NO_PAD.decode(payload).ok()?).ok()
    }

    pub fn issue_session(
        &self,
        connection: &Connection,
        subject: &str,
        scopes: &[String],
        method: SessionMethod,
        client: &ClientMetadata,
    ) -> rusqlite::Result<IssuedSession> {
        self.issue_session_with_ceiling(connection, subject, scopes, method, client, None)
    }

    /// [`Auth::issue_session`] with a runtime-mode ceiling (`rtc`), as an approved MCP client's.
    pub fn issue_session_with_ceiling(
        &self,
        connection: &Connection,
        subject: &str,
        scopes: &[String],
        method: SessionMethod,
        client: &ClientMetadata,
        runtime_mode_ceiling: Option<&str>,
    ) -> rusqlite::Result<IssuedSession> {
        self.issue(
            connection,
            &NewSession {
                subject,
                scopes,
                method,
                client,
                runtime_mode_ceiling,
                peer_link: false,
                proof_key: None,
                ttl_ms: None,
            },
        )
    }

    /// `SessionStore.issue`, claims in its order: `jkt`, `rtc`, `plk` and `rnw` before `iat`.
    pub fn issue(
        &self,
        connection: &Connection,
        session: &NewSession<'_>,
    ) -> rusqlite::Result<IssuedSession> {
        let NewSession {
            subject,
            scopes,
            method,
            client,
            ..
        } = session;
        let session_id = uuid::Uuid::new_v4().to_string();
        let issued_at = time::now_ms();
        let token_ttl = session.ttl_ms.unwrap_or(match session.proof_key {
            Some(_) => DPOP_TOKEN_TTL_MS,
            None => SESSION_TTL_MS,
        });
        let expires_at = issued_at + token_ttl;
        // Only a plain pairing link's session renews: its row outlives the token.
        let renewable = session.proof_key.is_some() && *subject == PAIRING_LINK_SUBJECT;
        let row_expires_at = if renewable {
            issued_at + SESSION_TTL_MS
        } else {
            expires_at
        };
        let mut claims = json!({
            "v": 1,
            "kind": "session",
            "sid": session_id,
            "sub": subject,
            "scopes": scopes,
            "method": method.as_str(),
        });
        if let Some(key) = session.proof_key {
            claims["jkt"] = json!(key);
        }
        if let Some(ceiling) = session.runtime_mode_ceiling {
            claims["rtc"] = json!(ceiling);
        }
        if session.peer_link {
            claims["plk"] = json!(1);
        }
        if renewable {
            claims["rnw"] = json!(1);
        }
        claims["iat"] = json!(issued_at);
        claims["exp"] = json!(expires_at);
        connection.execute(
            "INSERT INTO auth_sessions (session_id, subject, scopes, method, client_label,
               client_ip_address, client_user_agent, client_device_type, client_os, client_browser,
               issued_at, expires_at, revoked_at, proof_key_thumbprint)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, NULL, ?13)",
            params![
                session_id,
                subject,
                Value::from(scopes.to_vec()).to_string(),
                method.as_str(),
                client.label,
                client.ip_address,
                client.user_agent,
                client.device_type.as_deref().unwrap_or("unknown"),
                client.os,
                client.browser,
                time::format_iso(issued_at),
                time::format_iso(row_expires_at),
                session.proof_key,
            ],
        )?;
        if let Some(key) = session.proof_key {
            self.latest_by_proof_key
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .insert(key.to_owned(), session_id.clone());
        }
        self.notify_access_changed();
        Ok(IssuedSession {
            token: self.encode_token(&claims),
            session_id,
            expires_at_ms: expires_at,
        })
    }

    /// `SessionStore.renew`: a fresh token for the session `token` belongs to, even one that ran
    /// out, while its row lasts. The proof is spent once nothing else can refuse the renewal.
    pub fn renew(
        &self,
        connection: &Connection,
        token: &str,
        proof: &Proof,
    ) -> rusqlite::Result<Result<(IssuedSession, Vec<String>), CredentialFailure>> {
        const INVALID: CredentialFailure = CredentialFailure::Invalid;
        let Some(mut claims) = self
            .decode_token(token)
            .filter(|claims| claims["kind"] == "session")
        else {
            return Ok(Err(INVALID));
        };
        if claims["rnw"] != 1 || claims["jkt"] != proof.thumbprint {
            return Ok(Err(INVALID));
        }
        let Some(session_id) = claims["sid"].as_str().map(str::to_owned) else {
            return Ok(Err(INVALID));
        };
        let row = match self.session_row(connection, &session_id) {
            Ok(row) => row,
            Err(failure) => return Ok(Err(failure)),
        };
        if let Err(failure) = proof.consume(&self.secrets) {
            return Ok(Err(failure));
        }
        let now = time::now_ms();
        let expires_at = now + DPOP_TOKEN_TTL_MS;
        let extended = connection.execute(
            "UPDATE auth_sessions SET expires_at = ?1
             WHERE session_id = ?2 AND revoked_at IS NULL AND expires_at > ?3",
            params![
                time::format_iso(now + SESSION_TTL_MS),
                session_id,
                time::format_iso(now),
            ],
        )?;
        if extended == 0 {
            return Ok(Err(INVALID));
        }
        claims["iat"] = json!(now);
        claims["exp"] = json!(expires_at);
        self.notify_access_changed();
        Ok(Ok((
            IssuedSession {
                token: self.encode_token(&claims),
                session_id,
                expires_at_ms: expires_at,
            },
            row.scopes,
        )))
    }

    /// Spends the proof a new renewable session is bound with; other bound sessions leave theirs.
    pub fn spend_binding_proof(
        &self,
        subject: &str,
        proof: &Proof,
    ) -> Result<(), CredentialFailure> {
        if subject == PAIRING_LINK_SUBJECT {
            proof.consume(&self.secrets)
        } else {
            Ok(())
        }
    }

    /// Verifies a session token against its signature and its `auth_sessions` row. A token bound
    /// to a key ([`Session::proof_key`]) still needs its proof checked.
    pub fn verify_session_token(
        &self,
        connection: &Connection,
        token: &str,
    ) -> Result<Session, CredentialFailure> {
        let claims = self.decode_token(token).ok_or(CredentialFailure::Invalid)?;
        let version = claims.get("v").and_then(Value::as_i64);
        if !matches!(version, Some(1 | 2)) || claims.get("kind") != Some(&json!("session")) {
            return Err(CredentialFailure::Invalid);
        }
        let session_id = claims
            .get("sid")
            .and_then(Value::as_str)
            .ok_or(CredentialFailure::Invalid)?;
        let exp = claims
            .get("exp")
            .and_then(Value::as_i64)
            .ok_or(CredentialFailure::Invalid)?;
        let peer_link = claims.get("plk") == Some(&json!(1));
        let row = self.session_row(connection, session_id)?;
        let now = time::now_ms();
        if !peer_link && exp <= now {
            return Err(CredentialFailure::Expired);
        }
        Ok(Session {
            session_id: session_id.to_owned(),
            subject: claims
                .get("sub")
                .and_then(Value::as_str)
                .unwrap_or(&row.subject)
                .to_owned(),
            scopes: row.scopes,
            method: claims
                .get("method")
                .and_then(Value::as_str)
                .unwrap_or(&row.method)
                .to_owned(),
            expires_at_ms: if peer_link { row.expires_at_ms } else { exp },
            settings_client: SettingsClient::default(),
            rpc_client_id: 0,
            upload_route: UploadRoute::default(),
            proof_key: claims["jkt"].as_str().map(str::to_owned),
        })
    }

    fn session_row(
        &self,
        connection: &Connection,
        session_id: &str,
    ) -> Result<SessionRow, CredentialFailure> {
        let row = connection
            .query_row(
                "SELECT subject, scopes, method, expires_at, revoked_at FROM auth_sessions WHERE session_id = ?1",
                [session_id],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                        row.get::<_, String>(3)?,
                        row.get::<_, Option<String>>(4)?,
                    ))
                },
            )
            .optional()
            .map_err(|_| CredentialFailure::Invalid)?
            .ok_or(CredentialFailure::Invalid)?;
        let (subject, scopes, method, expires_at, revoked_at) = row;
        if revoked_at.is_some() {
            return Err(CredentialFailure::Revoked);
        }
        let expires_at_ms = time::parse_iso(&expires_at).ok_or(CredentialFailure::Invalid)?;
        if expires_at_ms <= time::now_ms() {
            return Err(CredentialFailure::Expired);
        }
        Ok(SessionRow {
            subject,
            scopes: serde_json::from_str(&scopes).map_err(|_| CredentialFailure::Invalid)?,
            method,
            expires_at_ms,
        })
    }

    /// `awaitInvalidation`: whether a socket opened with `session` may stay open. `chain` holds
    /// the sessions it has used, oldest first. Revoking any of them ends it; when the last runs
    /// out it moves to the newest session of the same key, if that grants no less.
    pub fn socket_is_live(
        &self,
        connection: &Connection,
        session: &Session,
        chain: &mut Vec<String>,
    ) -> bool {
        let mut last = Err(CredentialFailure::Invalid);
        for id in chain.iter() {
            last = self.session_row(connection, id);
            if matches!(&last, Err(failure) if *failure != CredentialFailure::Expired) {
                return false;
            }
        }
        while last.is_err() {
            let key = session.proof_key.clone().or_else(|| {
                connection
                    .query_row(
                        "SELECT proof_key_thumbprint FROM auth_sessions WHERE session_id = ?1",
                        [&session.session_id],
                        |row| row.get(0),
                    )
                    .ok()
                    .flatten()
            });
            let newest = key.and_then(|key| {
                self.latest_by_proof_key
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .get(&key)
                    .cloned()
            });
            let Some(newest) = newest.filter(|id| !chain.contains(id)) else {
                return false;
            };
            last = self.session_row(connection, &newest);
            let grants_no_less = last.as_ref().is_ok_and(|row| {
                row.subject == session.subject
                    && session
                        .scopes
                        .iter()
                        .all(|scope| row.scopes.contains(scope))
            });
            if !grants_no_less {
                return false;
            }
            chain.push(newest);
        }
        true
    }

    pub fn issue_websocket_ticket(
        &self,
        session: &Session,
        audience: Option<&str>,
    ) -> (String, i64) {
        let issued_at = time::now_ms();
        let expires_at = issued_at + WEBSOCKET_TICKET_TTL_MS;
        let mut claims = serde_json::Map::new();
        claims.insert("v".into(), json!(1));
        claims.insert("kind".into(), json!("websocket"));
        claims.insert("sid".into(), json!(session.session_id));
        if let Some(audience) = audience {
            claims.insert("aud".into(), json!(audience));
        }
        // Media routes share one ticket across images and streams, which carry no proofs.
        if let Some(key) = session
            .proof_key
            .as_ref()
            .filter(|_| audience == Some("rpc"))
        {
            claims.insert("jkt".into(), json!(key));
        }
        claims.insert("iat".into(), json!(issued_at));
        claims.insert("exp".into(), json!(expires_at));
        (self.encode_token(&Value::Object(claims)), expires_at)
    }

    /// `authenticateWebSocketUpgrade`: a request that may carry its credential as a `wsTicket`
    /// for `audience`, or for any route, and a key-bound ticket's proof as `dpop`.
    pub fn authenticate_upgrade(
        &self,
        connection: &Connection,
        headers: &HeaderMap,
        query: &HashMap<String, String>,
        audience: &str,
    ) -> Result<Session, CredentialFailure> {
        let Some(ticket) = query.get("wsTicket").filter(|t| !t.trim().is_empty()) else {
            return self.authenticate(connection, headers);
        };
        let session = self.verify_ticket(connection, ticket, audience)?;
        if let Some(key) = &session.proof_key {
            let sent = query.get("dpop").map(String::as_str);
            let proof = sent.filter(|_| !headers.contains_key("dpop"));
            dpop::check_request(headers, proof, Some(key), Some(ticket))?.consume(&self.secrets)?;
        }
        Ok(session)
    }

    fn verify_ticket(
        &self,
        connection: &Connection,
        ticket: &str,
        audience: &str,
    ) -> Result<Session, CredentialFailure> {
        let claims = self
            .decode_token(ticket)
            .ok_or(CredentialFailure::Invalid)?;
        if claims.get("kind") != Some(&json!("websocket")) {
            return Err(CredentialFailure::Invalid);
        }
        let exp = claims
            .get("exp")
            .and_then(Value::as_i64)
            .ok_or(CredentialFailure::Invalid)?;
        // The ticket ran out, not the session: its client only needs another.
        if exp <= time::now_ms() {
            return Err(CredentialFailure::Invalid);
        }
        let session_id = claims
            .get("sid")
            .and_then(Value::as_str)
            .ok_or(CredentialFailure::Invalid)?;
        let row = self.session_row(connection, session_id)?;
        if row.subject == MCP_CLIENT_SUBJECT || claims.get("aud").is_some_and(|aud| aud != audience)
        {
            return Err(CredentialFailure::Invalid);
        }
        Ok(Session {
            session_id: session_id.to_owned(),
            subject: row.subject,
            scopes: row.scopes,
            method: row.method,
            expires_at_ms: row.expires_at_ms,
            settings_client: SettingsClient::default(),
            rpc_client_id: 0,
            upload_route: UploadRoute::default(),
            proof_key: claims["jkt"].as_str().map(str::to_owned),
        })
    }

    /// The credential a request presents, in `selectRequestCredential` order: the session cookie,
    /// `Authorization: Bearer`, `Authorization: DPoP`, then the legacy cookie. Cookie credentials
    /// also pass the Origin check, and a key-bound token needs the request's DPoP proof.
    pub fn authenticate(
        &self,
        connection: &Connection,
        headers: &HeaderMap,
    ) -> Result<Session, CredentialFailure> {
        const UNBOUND: CredentialFailure = CredentialFailure::Dpop(DpopFailure::InvalidProof);
        let token = self.request_token(headers)?;
        let session = self.verify_session_token(connection, &token)?;
        // `rejectMcpClientAudience`: MCP and peer-link sessions only work on the MCP endpoint.
        if session.subject == MCP_CLIENT_SUBJECT {
            return Err(CredentialFailure::Invalid);
        }
        let shown = header(headers, "authorization")
            .map(str::trim)
            .and_then(|value| strip_scheme(value, "dpop"));
        match (&session.proof_key, shown) {
            (None, None) => {}
            (Some(key), Some(shown)) if shown == token => {
                dpop::check_request(headers, None, Some(key), Some(&token))?
                    .consume(&self.secrets)?;
            }
            _ => return Err(UNBOUND),
        }
        Ok(session)
    }

    fn request_token(&self, headers: &HeaderMap) -> Result<String, CredentialFailure> {
        let cookies = parse_cookies(headers);
        let authorization = header(headers, "authorization").map(str::trim);
        let bearer = authorization.and_then(|value| strip_scheme(value, "bearer"));
        let dpop = authorization.and_then(|value| strip_scheme(value, "dpop"));
        if let Some(token) = cookies.get(&self.cookie_name).filter(|t| !t.is_empty()) {
            self.check_cookie_origin(headers)?;
            return Ok(token.clone());
        }
        if let Some(token) = bearer.or(dpop) {
            return Ok(token.to_owned());
        }
        if let Some(token) = self
            .legacy_cookie_name
            .and_then(|name| cookies.get(name))
            .filter(|t| !t.is_empty())
        {
            self.check_cookie_origin(headers)?;
            return Ok(token.clone());
        }
        Err(CredentialFailure::Missing)
    }

    /// `EnvironmentAuth.ts:835-854`: a cookie is honoured cross-origin only for trusted origins.
    fn check_cookie_origin(&self, headers: &HeaderMap) -> Result<(), CredentialFailure> {
        let Some(origin) = header(headers, "origin") else {
            return Ok(());
        };
        if header(headers, "sec-fetch-site") == Some("same-origin")
            || self.trusted_origins.iter().any(|trusted| trusted == origin)
        {
            return Ok(());
        }
        let origin_host = url_host(origin).map(str::to_ascii_lowercase);
        let request_host = header(headers, "x-forwarded-host")
            .or_else(|| header(headers, "host"))
            .and_then(|value| value.split(',').next())
            .map(|value| value.trim().to_ascii_lowercase());
        if origin_host.is_some() && origin_host == request_host {
            Ok(())
        } else {
            Err(CredentialFailure::Invalid)
        }
    }

    pub fn create_pairing_link(
        &self,
        connection: &Connection,
        scopes: &[String],
        subject: &str,
        label: Option<&str>,
        ttl_ms: i64,
        proof_key: Option<&str>,
    ) -> rusqlite::Result<PairingLink> {
        let link = insert_pairing_link(
            connection, scopes, subject, label, ttl_ms, None, proof_key, false,
        )?;
        self.notify_access_changed();
        Ok(link)
    }

    /// `issueConnectCredential`: what the relay hands a device that connects through it. Where
    /// new devices need an approval, one that waits keeps its credential.
    pub fn issue_connect_credential(
        &self,
        connection: &Connection,
        proof_key: &str,
        require_approval: bool,
    ) -> rusqlite::Result<PairingLink> {
        let waits = require_approval
            && !connection.query_row(
                "SELECT EXISTS (SELECT 1 FROM auth_connect_devices WHERE proof_key_thumbprint = ?1)",
                [proof_key],
                |row| row.get::<_, bool>(0),
            )?;
        if waits {
            let waiting = connection
                .query_row(
                    "SELECT id, credential, expires_at FROM auth_pairing_links
                     WHERE proof_key_thumbprint = ?1 AND requires_connect_approval = 1
                       AND (revoked_at IS NULL OR connect_denied = 1)
                       AND consumed_at IS NULL AND expires_at > ?2
                     ORDER BY created_at DESC, id DESC
                     LIMIT 1",
                    [proof_key, &time::now_iso()],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get::<_, String>(2)?)),
                )
                .optional()?;
            if let Some((id, credential, expires_at)) = waiting {
                return Ok(PairingLink {
                    id,
                    credential,
                    expires_at_ms: time::parse_iso(&expires_at).unwrap_or_default(),
                });
            }
        }
        // Someone has to notice a request before they can approve it.
        let ttl_ms = if waits { 10 * 60_000 } else { 2 * 60_000 };
        let link = insert_pairing_link(
            connection,
            &standard_scopes(),
            CLOUD_CONNECT_SUBJECT,
            Some("T3 Connect"),
            ttl_ms,
            None,
            Some(proof_key),
            waits,
        )?;
        self.notify_access_changed();
        Ok(link)
    }

    /// Notes what a waiting device says about itself, the first time it asks.
    pub fn record_connect_request(
        &self,
        connection: &Connection,
        pairing_link_id: &str,
        client: &ClientMetadata,
    ) -> rusqlite::Result<()> {
        let noted = connection.execute(
            "UPDATE auth_pairing_links SET requested_client_json = ?1
             WHERE id = ?2 AND requires_connect_approval = 1 AND requested_client_json IS NULL",
            [&client.encode().to_string(), pairing_link_id],
        )?;
        if noted > 0 {
            self.notify_access_changed();
        }
        Ok(())
    }

    /// Remembers a device key that got in, so turning approval on later keeps it.
    pub fn trust_connect_device(
        &self,
        connection: &Connection,
        proof_key: &str,
        client: &ClientMetadata,
    ) -> rusqlite::Result<()> {
        connection.execute(
            "INSERT INTO auth_connect_devices (proof_key_thumbprint, client_json, approved_at)
             VALUES (?1, ?2, ?3)
             ON CONFLICT (proof_key_thumbprint) DO UPDATE
               SET client_json = COALESCE(excluded.client_json, auth_connect_devices.client_json)",
            [proof_key, &client.encode().to_string(), &time::now_iso()],
        )?;
        self.notify_access_changed();
        Ok(())
    }

    pub fn notify_access_changed(&self) {
        self.access_changes.send_modify(|revision| *revision += 1);
    }

    /// Consumes a one-time pairing credential (`PairingGrantStore.consume`). One bound to a key
    /// needs `proof_key` to be it.
    pub fn consume_pairing_credential(
        &self,
        connection: &Connection,
        credential: &str,
        requested_scopes: Option<&[String]>,
        proof_key: Option<&str>,
    ) -> Result<PairingGrant, ConsumeFailure> {
        let desktop = self.desktop.as_ref();
        if desktop.is_some_and(|desktop| desktop.accepts(credential, time::now_ms())) {
            return Ok(PairingGrant {
                scopes: grant(administrative_scopes(), requested_scopes)?,
                subject: DESKTOP_SUBJECT.to_owned(),
                label: None,
                desktop: true,
            });
        }
        let normalized: String = credential
            .chars()
            .filter(|c| !c.is_whitespace() && *c != '-')
            .collect();
        let is_code = normalized.len() == PAIRING_CODE_LENGTH
            && normalized
                .bytes()
                .all(|b| PAIRING_CODE_ALPHABET.contains(&b.to_ascii_uppercase()));
        let lookup = if is_code {
            normalized.to_ascii_uppercase()
        } else {
            credential.trim().to_owned()
        };
        let now = time::now_iso();
        let requested_json = requested_scopes.map(|s| Value::from(s.to_vec()).to_string());
        let row = connection
            .query_row(
                "UPDATE auth_pairing_links SET consumed_at = ?1
                 WHERE credential = ?2 AND revoked_at IS NULL AND consumed_at IS NULL
                   AND expires_at > ?1
                   AND subject NOT LIKE 'mcp-approval:%'
                   AND (proof_key_thumbprint IS NULL OR proof_key_thumbprint = ?4)
                   AND (requires_connect_approval = 0 OR proof_key_thumbprint IN
                     (SELECT proof_key_thumbprint FROM auth_connect_devices))
                   AND (?3 IS NULL OR EXISTS (
                     SELECT 1 FROM json_each(?3) AS requested
                     WHERE requested.value IN (SELECT value FROM json_each(auth_pairing_links.scopes))))
                 RETURNING scopes, subject, label",
                params![now, lookup, requested_json, proof_key],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, Option<String>>(2)?,
                    ))
                },
            )
            .optional()
            .map_err(|_| ConsumeFailure::Invalid)?;
        let Some((scopes, subject, label)) = row else {
            // A code that is good for other scopes, or for later, stays unspent, and its client
            // is told so.
            let unspent = connection
                .query_row(
                    "SELECT id, ?4 IS NULL OR EXISTS (
                       SELECT 1 FROM json_each(?4) AS requested
                       WHERE requested.value IN
                         (SELECT value FROM json_each(auth_pairing_links.scopes)))
                     FROM auth_pairing_links
                     WHERE credential = ?1 AND revoked_at IS NULL AND consumed_at IS NULL
                       AND expires_at > ?2
                       AND subject NOT LIKE 'mcp-approval:%'
                       AND (proof_key_thumbprint IS NULL OR proof_key_thumbprint = ?3)",
                    params![lookup, now, proof_key, requested_json],
                    |row| Ok((row.get::<_, String>(0)?, row.get::<_, bool>(1)?)),
                )
                .optional()
                .map_err(|_| ConsumeFailure::Invalid)?;
            return Err(match unspent {
                None => ConsumeFailure::Invalid,
                Some((_, false)) => ConsumeFailure::ScopeNotGranted,
                Some((pairing_link_id, true)) => {
                    ConsumeFailure::ApprovalPending { pairing_link_id }
                }
            });
        };
        self.notify_access_changed();
        let grant_scopes: Vec<String> =
            serde_json::from_str(&scopes).map_err(|_| ConsumeFailure::Invalid)?;
        Ok(PairingGrant {
            scopes: grant(grant_scopes, requested_scopes)?,
            subject,
            label,
            desktop: false,
        })
    }
}

/// What a credential for `allowed` gives a client that asked for `requested`.
fn grant(
    allowed: Vec<String>,
    requested: Option<&[String]>,
) -> Result<Vec<String>, ConsumeFailure> {
    let scopes = match requested {
        None => allowed,
        Some(requested) => {
            let mut granted = Vec::new();
            for scope in requested {
                if allowed.contains(scope) && !granted.contains(scope) {
                    granted.push(scope.clone());
                }
            }
            granted
        }
    };
    if scopes.is_empty() {
        return Err(ConsumeFailure::ScopeNotGranted);
    }
    Ok(scopes)
}

struct SessionRow {
    subject: String,
    scopes: Vec<String>,
    method: String,
    expires_at_ms: i64,
}

/// 12 characters from the pairing alphabet; `byte % 32` is unbiased for a 32-letter alphabet.
pub fn generate_pairing_code() -> String {
    let mut bytes = [0u8; PAIRING_CODE_LENGTH];
    getrandom::fill(&mut bytes).expect("system randomness");
    bytes
        .iter()
        .map(|byte| PAIRING_CODE_ALPHABET[usize::from(byte % 32)] as char)
        .collect()
}

/// Inserts a one-time pairing link (`AuthPairingLinks.ts:196-224`). Shared by the server and
/// `t3 pair`, which writes straight into the live database like the Node CLI does.
pub fn create_pairing_link(
    connection: &Connection,
    scopes: &[String],
    subject: &str,
    label: Option<&str>,
    ttl_ms: i64,
) -> rusqlite::Result<PairingLink> {
    insert_pairing_link(
        connection, scopes, subject, label, ttl_ms, None, None, false,
    )
}

/// `revokePairedClientsThePolicyDisallows`: ends sessions and unused codes whose way of pairing a
/// managed policy no longer allows, so a policy rolled out later takes effect at the next start.
pub fn revoke_disallowed(
    connection: &Connection,
    remote_allowed: bool,
    connect_allowed: bool,
) -> rusqlite::Result<usize> {
    let now = time::now_iso();
    // The startup link also pairs browsers on this machine; only a device elsewhere goes.
    let sessions = connection.execute(
        "UPDATE auth_sessions SET revoked_at = ?1
         WHERE revoked_at IS NULL AND expires_at > ?1
           AND ((?2 = 0 AND subject = 'one-time-token')
             OR (?3 = 0 AND subject = 'cloud-connect')
             OR (?2 = 0 AND subject = 'administrative-bootstrap'
               AND client_ip_address IS NOT NULL
               AND client_ip_address NOT IN ('localhost', '::1', '[::1]')
               AND client_ip_address NOT LIKE '127.%'))",
        params![now, remote_allowed, connect_allowed],
    )?;
    // Approval codes let an agent elsewhere sign in, as plain codes do.
    let links = connection.execute(
        "UPDATE auth_pairing_links SET revoked_at = ?1
         WHERE revoked_at IS NULL AND consumed_at IS NULL AND expires_at > ?1
           AND ((?2 = 0 AND (subject = 'one-time-token' OR subject LIKE 'mcp-approval:%'))
             OR (?3 = 0 AND subject = 'cloud-connect'))",
        params![now, remote_allowed, connect_allowed],
    )?;
    Ok(sessions + links)
}

/// An app approval code (`issueOneTimeToken` with `mcpApproval`): `<LEVEL>-<code>`, subject
/// `mcp-approval:<access>`, kept out of the pairing links clients list (no access change). With
/// no `prefix` it is a peer link's pairing code: a plain code for one link at that level.
pub fn create_mcp_approval_code(
    connection: &Connection,
    scopes: &[String],
    access: &str,
    prefix: Option<&str>,
    label: Option<&str>,
    ttl_ms: i64,
    proof_key: Option<&str>,
) -> rusqlite::Result<PairingLink> {
    let subject = match prefix {
        Some(_) => format!("mcp-approval:{access}"),
        None => format!("mcp-approval:peer-link:{access}"),
    };
    insert_pairing_link(
        connection, scopes, &subject, label, ttl_ms, prefix, proof_key, false,
    )
}

#[allow(clippy::too_many_arguments)]
fn insert_pairing_link(
    connection: &Connection,
    scopes: &[String],
    subject: &str,
    label: Option<&str>,
    ttl_ms: i64,
    approval_prefix: Option<&str>,
    proof_key: Option<&str>,
    needs_approval: bool,
) -> rusqlite::Result<PairingLink> {
    let id = uuid::Uuid::new_v4().to_string();
    let code = generate_pairing_code();
    let credential = match approval_prefix {
        Some(prefix) => format!("{prefix}-{code}"),
        None => code,
    };
    let created_at = time::now_ms();
    let expires_at = created_at + ttl_ms;
    connection.execute(
        "INSERT INTO auth_pairing_links (id, credential, method, scopes, subject, label,
           proof_key_thumbprint, requires_connect_approval, created_at, expires_at, consumed_at, revoked_at)
         VALUES (?1, ?2, 'one-time-token', ?3, ?4, ?5, ?8, ?9, ?6, ?7, NULL, NULL)",
        params![
            id,
            credential,
            Value::from(scopes.to_vec()).to_string(),
            subject,
            label,
            time::format_iso(created_at),
            time::format_iso(expires_at),
            proof_key,
            needs_approval,
        ],
    )?;
    Ok(PairingLink {
        id,
        credential,
        expires_at_ms: expires_at,
    })
}

/// `buildPairingUrl`: `<base>/pair#token=<credential>`, keeping what else the base asks for.
pub fn pairing_url(base: &str, credential: &str) -> String {
    let Ok(mut url) = url::Url::parse(base) else {
        return format!("{}/pair#token={credential}", base.trim_end_matches('/'));
    };
    url.set_path("/pair");
    if url.query_pairs().any(|(name, _)| name == "token") {
        let kept: Vec<(String, String)> = url
            .query_pairs()
            .filter(|(name, _)| name != "token")
            .map(|(name, value)| (name.into_owned(), value.into_owned()))
            .collect();
        url.set_query(None);
        if !kept.is_empty() {
            url.query_pairs_mut().extend_pairs(kept);
        }
    }
    url.set_fragment(Some(&format!("token={credential}")));
    url.into()
}

/// `t3code://pair?pairingUrl=<encoded>`.
pub fn pairing_app_link(pairing_url: &str) -> String {
    format!(
        "t3code://pair?pairingUrl={}",
        encode_uri_component(pairing_url)
    )
}

pub fn encode_uri_component(text: &str) -> String {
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

fn decode_uri_component(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%'
            && let Some(value) = text
                .get(index + 1..index + 3)
                .and_then(|hex| u8::from_str_radix(hex, 16).ok())
        {
            out.push(value);
            index += 3;
            continue;
        }
        out.push(bytes[index]);
        index += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

pub fn header<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers.get(name).and_then(|value| value.to_str().ok())
}

fn strip_scheme<'a>(value: &'a str, scheme: &str) -> Option<&'a str> {
    let (head, rest) = value.split_once(' ')?;
    head.eq_ignore_ascii_case(scheme)
        .then(|| rest.trim())
        .filter(|token| !token.is_empty())
}

pub fn parse_cookies(headers: &HeaderMap) -> HashMap<String, String> {
    let mut cookies = HashMap::new();
    for value in headers.get_all("cookie") {
        let Ok(text) = value.to_str() else { continue };
        for pair in text.split(';') {
            if let Some((name, value)) = pair.split_once('=') {
                cookies
                    .entry(name.trim().to_owned())
                    .or_insert_with(|| decode_uri_component(value.trim()));
            }
        }
    }
    cookies
}

fn url_origin(url: &str) -> Option<String> {
    let (scheme, rest) = url.split_once("://")?;
    let authority = rest.split(['/', '?', '#']).next()?;
    Some(format!("{scheme}://{authority}"))
}

fn url_host(url: &str) -> Option<&str> {
    let (_, rest) = url.split_once("://")?;
    rest.split(['/', '?', '#']).next()
}

/// `utils.ts:216-232`: the client's self-description, else what its user agent implies.
pub fn client_metadata(
    headers: &HeaderMap,
    peer_ip: Option<std::net::IpAddr>,
    label: Option<String>,
    device_type: Option<String>,
    os: Option<String>,
) -> ClientMetadata {
    let user_agent = header(headers, "user-agent").map(str::to_owned);
    let ua = user_agent.clone().unwrap_or_default().to_ascii_lowercase();
    let ip_address = match peer_ip {
        Some(ip) if ip.is_loopback() => header(headers, "x-forwarded-for")
            .and_then(|list| list.rsplit(',').next())
            .map(|ip| ip.trim().to_owned())
            .filter(|ip| !ip.is_empty())
            .or_else(|| Some(ip.to_string())),
        other => other.map(|ip| ip.to_string()),
    };
    let inferred_device = if ua.is_empty() {
        None
    } else if ua.contains("bot") || ua.contains("crawler") || ua.contains("spider") {
        Some("bot")
    } else if ua.contains("ipad") || ua.contains("tablet") {
        Some("tablet")
    } else if ua.contains("mobi") || ua.contains("iphone") || ua.contains("android") {
        Some("mobile")
    } else if ua.contains("windows") || ua.contains("macintosh") || ua.contains("linux") {
        Some("desktop")
    } else {
        None
    };
    let inferred_os = if ua.contains("iphone") || ua.contains("ipad") {
        Some("iOS")
    } else if ua.contains("android") {
        Some("Android")
    } else if ua.contains("mac os") || ua.contains("macintosh") {
        Some("macOS")
    } else if ua.contains("windows") {
        Some("Windows")
    } else if ua.contains("linux") {
        Some("Linux")
    } else {
        None
    };
    let browser = if ua.contains("edg/") {
        Some("Edge")
    } else if ua.contains("opr/") || ua.contains("opera") {
        Some("Opera")
    } else if ua.contains("firefox/") {
        Some("Firefox")
    } else if ua.contains("electron/") {
        Some("Electron")
    } else if ua.contains("chrome/") {
        Some("Chrome")
    } else if ua.contains("safari/") {
        Some("Safari")
    } else {
        None
    };
    ClientMetadata {
        label,
        ip_address,
        user_agent,
        device_type: device_type.or_else(|| inferred_device.map(str::to_owned)),
        os: os.or_else(|| inferred_os.map(str::to_owned)),
        browser: browser.map(str::to_owned),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn auth() -> Auth {
        let config = ServerConfig {
            port: Some(23901),
            ..ServerConfig::for_tests(std::path::Path::new("/tmp/m4/fresh-home"))
        };
        Auth::new(
            &config,
            23901,
            "env",
            b"0123456789abcdef0123456789abcdef".to_vec(),
        )
    }

    #[test]
    fn cookie_name_matches_the_node_server() {
        // Captured from a Node server on the same home and port.
        assert_eq!(auth().cookie_name, "t3_session_23901_36eb876a3b27");
    }

    #[test]
    fn tokens_round_trip_and_reject_tampering() {
        let auth = auth();
        let token = auth.encode_token(&json!({"v":1,"kind":"session","sid":"s"}));
        assert_eq!(auth.decode_token(&token).unwrap()["sid"], "s");
        let (payload, _) = token.split_once('.').unwrap();
        assert!(auth.decode_token(&format!("{payload}.AAAA")).is_none());
        assert!(auth.decode_token(&format!("{token}.x")).is_none());
        assert!(!token.contains('='));
    }

    #[test]
    fn pairing_codes_use_the_alphabet() {
        let code = generate_pairing_code();
        assert_eq!(code.len(), 12);
        assert!(code.bytes().all(|b| PAIRING_CODE_ALPHABET.contains(&b)));
    }

    #[test]
    fn app_link_encodes_like_encode_uri_component() {
        assert_eq!(
            pairing_app_link("http://127.0.0.1:23901/pair#token=8JFXHMHEHADQ"),
            "t3code://pair?pairingUrl=http%3A%2F%2F127.0.0.1%3A23901%2Fpair%23token%3D8JFXHMHEHADQ"
        );
    }
}
