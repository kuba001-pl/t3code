//! Requests to the T3 Connect relay and what its answers mean (`cloud/relayResponse.ts`). Errors
//! carry the relay's explanation and trace id, never anything of the request.

use std::time::Duration;

use reqwest::Method;
use serde_json::Value;

use super::config::text;
use crate::mcp_oauth::js_trim;
use crate::time;

pub const TIMEOUT: Duration = Duration::from_secs(10);
/// Making a tunnel takes the relay a while.
pub const PROVISION_TIMEOUT: Duration = Duration::from_secs(120);
const MAX_RETRY_AFTER_MS: f64 = 15.0 * 60.0 * 1000.0;

/// Only `Unavailable` is worth another try.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Rejection {
    Unauthorized,
    Forbidden,
    Rejected,
    Unavailable,
}

/// Boxed: it is part of the result of nearly everything here.
#[derive(Debug, Clone)]
pub struct RelayError(Box<Failure>);

#[derive(Debug, Clone)]
pub struct Failure {
    pub rejection: Rejection,
    pub message: String,
    /// How long the relay asked callers to wait.
    pub retry_after: Option<Duration>,
    /// The error the relay named, when it was one this server knows.
    pub tag: Option<String>,
    /// `retryAfterSeconds` of a refused publish, `reason` of a refused authorization.
    pub details: Value,
    /// The error of the HTTP client in Node's words, for a log.
    client_error: Option<String>,
}

impl std::ops::Deref for RelayError {
    type Target = Failure;

    fn deref(&self) -> &Failure {
        &self.0
    }
}

impl RelayError {
    /// `relayRequestError`: the request never got a usable answer.
    fn unavailable(reason: &str) -> Self {
        Self(Box::new(Failure {
            rejection: Rejection::Unavailable,
            message: format!(
                "Could not complete the T3 Connect relay request. {reason} Check this machine's \
                 network connection and relay availability, then retry."
            ),
            retry_after: None,
            tag: None,
            details: Value::Null,
            client_error: None,
        }))
    }

    fn of_client(reason: &str, client_error: String) -> Self {
        let mut error = Self::unavailable(reason);
        error.0.client_error = Some(client_error);
        error
    }

    /// The error as Node logs it.
    pub fn logged(&self) -> String {
        match &self.client_error {
            Some(error) => format!("HttpClientError: {error}"),
            None => format!("RelayRequestError: {}", self.message),
        }
    }

    pub fn unexpected() -> Self {
        Self::unavailable("The relay returned an unexpected response.")
    }
}

/// A client for the relay that never follows a redirect on its own: a redirected request would
/// carry its credential along.
pub fn client(follow_redirects: bool) -> reqwest::Client {
    let policy = if follow_redirects {
        reqwest::redirect::Policy::limited(20)
    } else {
        reqwest::redirect::Policy::custom(|attempt| {
            attempt.error("The relay redirected the request.")
        })
    };
    crate::http_client::builder()
        .redirect(policy)
        .build()
        .expect("a client with only a redirect policy builds")
}

/// One request, answered with the body `decode` accepts.
pub async fn request<T>(
    http: &reqwest::Client,
    method: Method,
    url: &str,
    token: Option<&str>,
    payload: Option<&Value>,
    timeout: Duration,
    decode: impl FnOnce(&Value) -> Option<T>,
) -> Result<T, RelayError> {
    let sent = format!("{method} {url}");
    let undecodable = |status: u16| {
        let error = format!("Decode error ({status} {sent})");
        RelayError::of_client("The relay request failed (DecodeError).", error)
    };
    let mut request = http.request(method, url).header("accept", "*/*");
    if let Some(token) = token {
        request = request.bearer_auth(token);
    }
    if let Some(payload) = payload {
        request = request
            .header("content-type", "application/json")
            .body(payload.to_string());
    }
    let exchange = async {
        let response = request.send().await.map_err(|_| {
            let error = format!("Transport error ({sent})");
            RelayError::of_client("The relay request failed (TransportError).", error)
        })?;
        let status = response.status().as_u16();
        let headers = response.headers().clone();
        let body = response.bytes().await.map_err(|_| undecodable(status));
        if !(200..300).contains(&status) {
            return Err(refused(status, &headers, &body.unwrap_or_default()));
        }
        let body = body?;
        let body: Value = if body.is_empty() {
            Value::Null
        } else {
            serde_json::from_slice(&body).map_err(|_| undecodable(status))?
        };
        decode(&body).ok_or_else(RelayError::unexpected)
    };
    tokio::time::timeout(timeout, exchange)
        .await
        .unwrap_or_else(|_| {
            Err(RelayError::unavailable(
                "The relay did not respond in time.",
            ))
        })
}

/// `filterRelayResponse` for any status but a success.
fn refused(status: u16, headers: &reqwest::header::HeaderMap, body: &[u8]) -> RelayError {
    let header = |name: &str| headers.get(name).and_then(|value| value.to_str().ok());
    let error: Value = serde_json::from_slice(body).unwrap_or_default();
    let known = protected_error(&error).zip(text(&error["traceId"]));
    let tag = known.as_ref().map(|_| error["_tag"].as_str().unwrap_or(""));
    let message = match &known {
        Some((message, trace)) => format!(
            "T3 Connect: {message}. {} Trace ID: {trace}.",
            recovery_hint(&error)
        ),
        None => {
            let ray = header("cf-ray").filter(|ray| {
                (1..=128).contains(&ray.len())
                    && ray.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
            });
            let ray = ray.map_or_else(String::new, |ray| format!(" Cloudflare Ray ID: {ray}."));
            format!(
                "T3 Connect relay returned HTTP {status} without a recognized error response. \
                 Check relay access and any proxy or firewall restrictions, then restart T3 Code.{ray}"
            )
        }
    };
    let rejection = match status {
        // Clock skew passes, so an expired proof is worth another; every other 401 is final.
        401 if tag == Some("RelayEnvironmentLinkProofExpiredError") => Rejection::Unavailable,
        401 => Rejection::Unauthorized,
        403 => Rejection::Forbidden,
        400..=499 if status != 408 && status != 429 => Rejection::Rejected,
        _ => Rejection::Unavailable,
    };
    let retry_after = header("retry-after")
        .filter(|_| rejection == Rejection::Unavailable && status != 401)
        .and_then(|value| parse_retry_after(value, time::now_ms()));
    RelayError(Box::new(Failure {
        client_error: None,
        rejection,
        message,
        retry_after,
        tag: tag.map(str::to_owned),
        details: if known.is_some() { error } else { Value::Null },
    }))
}

/// `Retry-After`: delay-seconds or an HTTP date.
fn parse_retry_after(value: &str, now_ms: i64) -> Option<Duration> {
    let value = js_trim(value);
    let millis = if !value.is_empty() && value.bytes().all(|b| b.is_ascii_digit()) {
        value.parse::<f64>().ok()? * 1000.0
    } else {
        let at = jiff::fmt::rfc2822::parse(value).ok()?;
        (at.timestamp().as_millisecond() - now_ms) as f64
    };
    (millis > 0.0).then(|| Duration::from_millis(millis.min(MAX_RETRY_AFTER_MS) as u64))
}

/// `RelayProtectedError`: the message of an error that has every field its kind needs.
pub fn protected_error(error: &Value) -> Option<String> {
    let reason = |known: &[&str]| {
        error["reason"]
            .as_str()
            .filter(|reason| known.contains(reason))
            .map(str::to_owned)
    };
    let optional = |name: &str, valid: fn(&Value) -> bool| error.get(name).is_none_or(valid);
    let dpop = |value: &Value| {
        value.as_str().is_some_and(|reason| {
            matches!(
                reason,
                "time_window"
                    | "key_mismatch"
                    | "request_mismatch"
                    | "token_mismatch"
                    | "replay"
                    | "invalid_proof"
            )
        })
    };
    let failure = |value: &Value| {
        value.as_str().is_some_and(|failure| {
            matches!(
                failure,
                "tunnel_down"
                    | "origin_unreachable"
                    | "dns"
                    | "tls"
                    | "refused"
                    | "timeout"
                    | "invalid_response"
                    | "unknown"
            )
        })
    };
    let (code, message) = match error["_tag"].as_str()? {
        "RelayAuthInvalidError" if optional("dpopFailureReason", dpop) => (
            "auth_invalid",
            format!(
                "Relay authentication failed: {}",
                reason(&[
                    "missing_bearer",
                    "invalid_bearer",
                    "invalid_dpop",
                    "not_authorized"
                ])?
            ),
        ),
        "RelayEnvironmentLinkProofExpiredError" => (
            "environment_link_proof_expired",
            "Relay environment link proof expired".into(),
        ),
        "RelayEnvironmentLinkProofInvalidError" => (
            "environment_link_proof_invalid",
            format!(
                "Relay environment link proof is invalid: {}",
                reason(&[
                    "invalid_signature_or_scope",
                    "descriptor_mismatch",
                    "replayed_nonce",
                    "challenge_invalid",
                    "origin_not_allowed",
                    "endpoint_not_secure",
                    "environment_key_mismatch",
                ])?
            ),
        ),
        "RelayEnvironmentConnectNotAuthorizedError" => {
            let base = "Relay environment connection is not authorized";
            let message = match error.get("reason") {
                None => base.to_owned(),
                Some(_) => format!(
                    "{base}: {}",
                    reason(&[
                        "client_proof_key_thumbprint_missing",
                        "environment_link_not_found",
                        "endpoint_provider_not_managed",
                        "managed_endpoint_allocation_not_found",
                        "managed_endpoint_base_domain_not_configured",
                        "managed_endpoint_allocation_not_ready",
                        "managed_endpoint_hostname_invalid",
                        "managed_endpoint_mismatch",
                    ])?
                ),
            };
            ("environment_connect_not_authorized", message)
        }
        "RelayEnvironmentEndpointUnavailableError"
            if optional("endpointFailure", failure)
                && optional("endpointStatus", Value::is_number) =>
        {
            (
                "environment_endpoint_unavailable",
                format!(
                    "Relay environment endpoint is unavailable: {}",
                    reason(&["endpoint_request_failed", "endpoint_response_invalid"])?
                ),
            )
        }
        "RelayEnvironmentEndpointTimedOutError" => (
            "environment_endpoint_timed_out",
            "Relay environment endpoint request timed out".into(),
        ),
        "RelayEnvironmentLinkFailedError" => (
            "environment_link_failed",
            format!(
                "Relay environment link failed: {}",
                reason(&[
                    "link_persistence_failed",
                    "credential_persistence_failed",
                    "replay_persistence_failed",
                    "internal_error",
                ])?
            ),
        ),
        "RelayEnvironmentLinkUnavailableError"
            if optional("provisioningStage", |stage| text(stage).is_some()) =>
        {
            (
                "environment_link_unavailable",
                format!(
                    "Relay environment link is unavailable: {}",
                    reason(&[
                        "managed_endpoint_not_configured",
                        "managed_endpoint_provisioning_failed",
                    ])?
                ),
            )
        }
        "RelayEnvironmentLinkLimitExceededError" => {
            let limit = error["maxTunnels"].as_f64()?;
            (
                "environment_link_limit_exceeded",
                format!(
                    "Relay managed tunnel limit reached: this account allows at most {limit} tunnels"
                ),
            )
        }
        "RelayAgentActivityPublishProofExpiredError" => (
            "agent_activity_publish_proof_expired",
            "Relay agent activity publish proof expired".into(),
        ),
        "RelayAgentActivityPublishProofInvalidError" => (
            "agent_activity_publish_proof_invalid",
            format!(
                "Relay agent activity publish proof is invalid: {}",
                reason(&["invalid_signature_or_payload", "replayed_nonce"])?
            ),
        ),
        "RelayAgentActivityPublishRateLimitedError"
            if error["retryAfterSeconds"]
                .as_f64()
                .is_some_and(|seconds| seconds >= 1.0 && seconds.fract() == 0.0) =>
        {
            (
                "agent_activity_publish_rate_limited",
                "Too many agent activity publishes for this environment".into(),
            )
        }
        "RelayHostRequestInvalidError" => (
            "host_request_invalid",
            format!(
                "Host request is invalid: {}",
                reason(&["invalid_proof", "invalid_address", "key_mismatch"])?
            ),
        ),
        "RelayHostRequestNotFoundError" => {
            ("host_request_not_found", "Host request not found".into())
        }
        "RelayHostRequestConflictError" => {
            let status = error["status"].as_str().filter(|status| {
                matches!(
                    *status,
                    "pending" | "approved" | "linked" | "rejected" | "cancelled" | "expired"
                )
            })?;
            (
                "host_request_conflict",
                format!("Host request is already {status}"),
            )
        }
        "RelayHostRequestRateLimitedError" => (
            "host_request_rate_limited",
            "Too many pending host requests for this address".into(),
        ),
        "RelayInternalError" => (
            "internal_error",
            format!(
                "Relay internal error: {}",
                reason(&[
                    "database_unavailable",
                    "persistence_failed",
                    "upstream_unavailable",
                    "internal_error",
                ])?
            ),
        ),
        _ => return None,
    };
    (error["code"] == code).then_some(message)
}

fn recovery_hint(error: &Value) -> &'static str {
    const CLOCK: &str = "Check this machine's date and time, update T3 Code, then restart it.";
    match error["_tag"].as_str().unwrap_or_default() {
        "RelayEnvironmentLinkLimitExceededError" => {
            "Unlink an unused environment in T3 Connect, then restart T3 Code on this machine."
        }
        "RelayAuthInvalidError" => {
            "Run `t3 connect login` to check this machine's authorization. If the stored credential was revoked, sign out with `t3 connect logout`, then run `t3 connect` again. Restart T3 Code after signing in."
        }
        "RelayEnvironmentLinkProofInvalidError"
            if error["reason"] == "environment_key_mismatch" =>
        {
            "T3 Connect already has this environment linked with a different key. Unlink it in T3 Connect, then restart T3 Code on this machine."
        }
        "RelayEnvironmentLinkProofInvalidError" | "RelayEnvironmentLinkProofExpiredError" => CLOCK,
        _ => {
            "Retry when the relay is available. If this continues, include the trace ID when reporting it."
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_wait_is_bounded_and_an_unknown_error_quotes_nothing() {
        let wait = |value: &str| parse_retry_after(value, 784_111_777_000);
        assert_eq!(wait("30"), Some(Duration::from_secs(30)));
        assert_eq!(wait("86400"), Some(Duration::from_secs(900)));
        assert_eq!(
            wait("Sun, 06 Nov 1994 08:50:37 GMT"),
            Some(Duration::from_secs(60))
        );
        assert_eq!(wait("Sun, 06 Nov 1994 08:49:37 GMT"), None);
        assert_eq!(wait("0"), None);

        let headers = reqwest::header::HeaderMap::new();
        let secret = json!({"_tag": "Other", "code": "x", "traceId": "t", "token": "hunter2"});
        let error = refused(503, &headers, secret.to_string().as_bytes());
        assert!(!error.message.contains("hunter2"), "{}", error.message);
    }
}
