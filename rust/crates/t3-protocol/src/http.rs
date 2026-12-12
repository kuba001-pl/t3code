//! HTTP bodies: discovery, pairing/auth, and tagged error bodies (`C/environmentHttp.ts`,
//! `C/auth.ts`, `C/environment.ts`).

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::common::{EnvironmentId, IsoDateTime};
use crate::serde_util::Extra;

pub const WELL_KNOWN_ENVIRONMENT_PATH: &str = "/.well-known/t3/environment";
pub const OAUTH_TOKEN_PATH: &str = "/oauth/token";
pub const AUTH_SESSION_PATH: &str = "/api/auth/session";
pub const WEBSOCKET_TICKET_PATH: &str = "/api/auth/websocket-ticket/rpc";
pub const WEBSOCKET_PATH: &str = "/ws";

/// The orchestration protocol this crate speaks. `/ws` answers 426 to anything else.
pub const ORCHESTRATION_PROTOCOL_VERSION: u32 = 2;
/// Required on `/api/orchestration/*` HTTP routes, value [`ORCHESTRATION_PROTOCOL_VERSION`].
pub const ORCHESTRATION_PROTOCOL_HEADER: &str = "x-t3-orchestration-protocol";

pub const TOKEN_EXCHANGE_GRANT_TYPE: &str = "urn:ietf:params:oauth:grant-type:token-exchange";
pub const BOOTSTRAP_TOKEN_TYPE: &str = "urn:t3:params:oauth:token-type:environment-bootstrap";
pub const ACCESS_TOKEN_TYPE: &str = "urn:ietf:params:oauth:token-type:access_token";

/// `ExecutionEnvironmentDescriptor` (`C/environment.ts:265-280`), from `GET /.well-known/t3/environment`
/// and `ServerConfig.environment`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EnvironmentDescriptor {
    pub environment_id: EnvironmentId,
    pub label: String,
    pub platform: EnvironmentPlatform,
    pub server_version: String,
    /// Absent means protocol 1.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub orchestration_protocol_version: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub database_migration: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub always_on: Option<bool>,
    pub capabilities: EnvironmentCapabilities,
    #[serde(flatten)]
    pub extra: Extra,
}

impl EnvironmentDescriptor {
    pub fn protocol_version(&self) -> u32 {
        self.orchestration_protocol_version.unwrap_or(1)
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EnvironmentPlatform {
    /// `darwin | linux | windows | unknown`.
    pub os: String,
    /// `arm64 | x64 | other`.
    pub arch: String,
    #[serde(flatten)]
    pub extra: Extra,
}

/// Feature advertisements (`C/environment.ts:94-262`). Every key is optional; absent means an
/// older server. Only the ones the Rust client reads are typed.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EnvironmentCapabilities {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ws_ack_window: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thread_stop: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub access_token_renewal: Option<bool>,
    #[serde(flatten)]
    pub extra: Extra,
}

/// `ServerAuthDescriptor` (`C/auth.ts:186-193`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ServerAuthDescriptor {
    /// `desktop-managed-local | loopback-browser | remote-reachable | unsafe-no-auth`.
    pub policy: String,
    pub bootstrap_methods: Vec<String>,
    pub session_methods: Vec<String>,
    pub session_cookie_name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub server_update_scope: Option<String>,
}

/// `AuthTokenExchangeRequest` (`C/auth.ts:231-242`), sent form-urlencoded to `POST /oauth/token`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TokenExchangeRequest {
    pub grant_type: String,
    pub subject_token: String,
    pub subject_token_type: String,
    pub requested_token_type: String,
    /// Space-separated scopes; absent requests the whole grant.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_label: Option<String>,
    /// `desktop | mobile | tablet | bot | unknown`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_device_type: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_os: Option<String>,
}

impl TokenExchangeRequest {
    /// Exchanges a pairing credential for a bearer access token.
    pub fn pairing(credential: impl Into<String>) -> Self {
        Self {
            grant_type: TOKEN_EXCHANGE_GRANT_TYPE.into(),
            subject_token: credential.into(),
            subject_token_type: BOOTSTRAP_TOKEN_TYPE.into(),
            requested_token_type: ACCESS_TOKEN_TYPE.into(),
            scope: None,
            client_label: None,
            client_device_type: None,
            client_os: None,
        }
    }
}

/// `AuthAccessTokenResult` (`C/auth.ts:244-250`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TokenResponse {
    pub access_token: String,
    pub issued_token_type: String,
    /// `Bearer | DPoP`.
    pub token_type: String,
    /// Seconds.
    pub expires_in: f64,
    pub scope: String,
}

/// `AuthSessionState` (`C/auth.ts:538-547`), from `GET /api/auth/session`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AuthSessionState {
    pub authenticated: bool,
    pub auth: ServerAuthDescriptor,
    /// Legacy scope subset, for old clients.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scopes: Option<Vec<String>>,
    /// Exact scopes; when present, they win over `scopes`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub permissions: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_method: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<IsoDateTime>,
}

/// `AuthWebSocketTicketResult` (`C/auth.ts:253-256`). Single use, 5 minutes.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WebSocketTicket {
    pub ticket: String,
    pub expires_at: IsoDateTime,
}

/// Tagged HTTP error bodies (`C/environmentHttp.ts:191-330`). `traceId` is always present.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "_tag")]
pub enum HttpError {
    /// 400.
    EnvironmentRequestInvalidError(HttpErrorFields),
    /// 401: `reason` is `missing_credential | invalid_credential`.
    EnvironmentAuthInvalidError(HttpErrorFields),
    /// 403: carries `requiredScope` and `requiredPermission?` in `extra`.
    EnvironmentScopeRequiredError(HttpErrorFields),
    /// 403.
    EnvironmentConnectApprovalPendingError(HttpErrorFields),
    /// 404: `reason: thread_not_found`.
    EnvironmentResourceNotFoundError(HttpErrorFields),
    /// 500.
    EnvironmentInternalError(HttpErrorFields),
    /// Untagged bodies, such as the 426 protocol mismatch.
    #[serde(untagged)]
    Other(Value),
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HttpErrorFields {
    pub code: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trace_id: Option<String>,
    #[serde(flatten)]
    pub extra: Extra,
}

/// Parses `<base>/pair#token=<credential>` into `(base, credential)`.
pub fn parse_pairing_url(url: &str) -> Option<(String, String)> {
    let (before, fragment) = url.split_once('#')?;
    let credential = fragment
        .split('&')
        .find_map(|pair| pair.strip_prefix("token="))?
        .to_owned();
    let base = before.strip_suffix("/pair").unwrap_or(before);
    (!credential.is_empty()).then(|| (base.trim_end_matches('/').to_owned(), credential))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn pairing_request_matches_the_form_fields() {
        let request = TokenExchangeRequest::pairing("ABCDEF234567");
        assert_eq!(
            serde_json::to_value(&request).unwrap(),
            json!({
                "grant_type": TOKEN_EXCHANGE_GRANT_TYPE,
                "subject_token": "ABCDEF234567",
                "subject_token_type": BOOTSTRAP_TOKEN_TYPE,
                "requested_token_type": ACCESS_TOKEN_TYPE,
            })
        );
    }

    #[test]
    fn parses_pairing_urls() {
        assert_eq!(
            parse_pairing_url("http://127.0.0.1:7033/pair#token=W8LQ8Q3VPX8M"),
            Some(("http://127.0.0.1:7033".into(), "W8LQ8Q3VPX8M".into()))
        );
        assert_eq!(parse_pairing_url("http://host/pair"), None);
    }

    #[test]
    fn decodes_error_bodies() {
        let error: HttpError = serde_json::from_value(json!({
            "_tag":"EnvironmentAuthInvalidError","code":"auth_invalid","reason":"invalid_credential","traceId":"t1"
        }))
        .unwrap();
        assert!(
            matches!(error, HttpError::EnvironmentAuthInvalidError(ref f) if f.reason.as_deref() == Some("invalid_credential"))
        );
        let upgrade: HttpError = serde_json::from_value(json!({
            "code":"orchestration_protocol_incompatible","message":"m","orchestrationProtocolVersion":2
        }))
        .unwrap();
        assert!(matches!(upgrade, HttpError::Other(_)));
    }
}
