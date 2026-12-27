//! One connection attempt: which saved address answers, whether it is the expected environment,
//! and why it failed (`connection/driver.ts`, `connection/errors.ts`).

use std::time::Duration;

use futures_util::StreamExt;
use futures_util::stream::FuturesUnordered;
use t3_protocol::http::{
    EnvironmentDescriptor, HttpError, ORCHESTRATION_PROTOCOL_VERSION, WELL_KNOWN_ENVIRONMENT_PATH,
};
use tokio::time::{Instant, sleep_until, timeout};
use tokio_tungstenite::tungstenite;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::header::AUTHORIZATION;
use url::Url;

use crate::connection::{Socket, socket_url};
use crate::http::{self, HttpRequestError};
use crate::{ConnectOptions, Route};

/// A relay can accept TCP and then stall the TLS or upgrade step; never wait on it forever.
const OPEN_TIMEOUT: Duration = Duration::from_secs(15);
const DESCRIPTOR_TIMEOUT: Duration = Duration::from_secs(10);
/// With several routes, how long each has to answer before the others are tried.
const ROUTE_CHECK_TIMEOUT: Duration = Duration::from_millis(2_500);
/// Routes are tried in saved order until this has passed, then in the order they answer.
const ROUTE_HEAD_START: Duration = Duration::from_millis(500);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FailureReason {
    Authentication,
    Permission,
    Configuration,
    /// The two sides speak different protocol versions.
    Unsupported,
    Network,
    Timeout,
    RemoteUnavailable,
    ApprovalPending,
}

impl FailureReason {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Authentication => "authentication",
            Self::Permission => "permission",
            Self::Configuration => "configuration",
            Self::Unsupported => "unsupported",
            Self::Network => "network",
            Self::Timeout => "timeout",
            Self::RemoteUnavailable => "remote-unavailable",
            Self::ApprovalPending => "approval-pending",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FailureCause {
    MissingCredential,
    SessionExpired,
    SessionRevoked,
    ApprovalPending,
}

impl FailureCause {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::MissingCredential => "missing_credential",
            Self::SessionExpired => "session_expired",
            Self::SessionRevoked => "session_revoked",
            Self::ApprovalPending => "approval_pending",
        }
    }
}

/// Why an attempt failed. `detail` is the sentence the UI shows.
#[derive(Debug, Clone, PartialEq, thiserror::Error)]
#[error("{detail}")]
pub struct ConnectError {
    pub reason: FailureReason,
    pub cause: Option<FailureCause>,
    pub detail: String,
    pub http_status: Option<u16>,
    pub trace_id: Option<String>,
    /// The server is too old for this client and can update itself.
    pub server_update_required: bool,
}

impl ConnectError {
    pub fn new(reason: FailureReason, detail: impl Into<String>) -> Self {
        Self {
            reason,
            cause: None,
            detail: detail.into(),
            http_status: None,
            trace_id: None,
            server_update_required: false,
        }
    }

    /// Retrying can't help until something changes: the user must act.
    pub fn is_blocked(&self) -> bool {
        matches!(
            self.reason,
            FailureReason::Authentication
                | FailureReason::Permission
                | FailureReason::Configuration
                | FailureReason::Unsupported
        )
    }

    /// The host itself refused this device, which pairing again fixes.
    pub fn is_refusal(&self) -> bool {
        matches!(
            self.reason,
            FailureReason::Authentication | FailureReason::Permission
        )
    }

    fn refused(status: u16, body: Option<&HttpError>, url: &Url) -> Self {
        let error = match body {
            Some(HttpError::EnvironmentAuthInvalidError(fields)) => {
                let failure = fields
                    .extra
                    .get("credentialFailureReason")
                    .and_then(|reason| reason.as_str());
                let (cause, detail) = match (fields.reason.as_deref(), failure) {
                    (Some("missing_credential"), _) => (
                        Some(FailureCause::MissingCredential),
                        "The environment did not receive credentials for this request.",
                    ),
                    (_, Some("session_expired")) => (
                        Some(FailureCause::SessionExpired),
                        "The environment session has expired.",
                    ),
                    (_, Some("session_revoked")) => (
                        Some(FailureCause::SessionRevoked),
                        "The environment session was revoked.",
                    ),
                    _ => (None, "The environment credential is invalid."),
                };
                Self {
                    cause,
                    ..Self::new(FailureReason::Authentication, detail)
                }
            }
            Some(HttpError::EnvironmentScopeRequiredError(_)) => Self::new(
                FailureReason::Permission,
                "The environment credential does not grant the required access.",
            ),
            Some(HttpError::EnvironmentConnectApprovalPendingError(_)) => Self {
                cause: Some(FailureCause::ApprovalPending),
                ..Self::new(
                    FailureReason::ApprovalPending,
                    "This device is waiting for approval on the host.",
                )
            },
            Some(HttpError::EnvironmentRequestInvalidError(_)) => Self::new(
                FailureReason::Configuration,
                "The environment rejected the authentication request.",
            ),
            Some(HttpError::EnvironmentResourceNotFoundError(_)) => Self::new(
                FailureReason::Configuration,
                "The environment endpoint could not be found.",
            ),
            Some(HttpError::EnvironmentInternalError(_)) => Self::new(
                FailureReason::RemoteUnavailable,
                "The environment could not authorize the connection.",
            ),
            _ if status == 401 => Self::new(
                FailureReason::Authentication,
                "The environment credential is invalid.",
            ),
            _ if status == 403 => Self::new(
                FailureReason::Permission,
                "The environment credential does not grant the required access.",
            ),
            _ if status == 426 => Self::new(
                FailureReason::Unsupported,
                "This client is not supported by this server.",
            ),
            _ => Self::new(
                FailureReason::RemoteUnavailable,
                format!("Remote environment endpoint {url} returned undeclared status {status}."),
            ),
        };
        let trace_id = match body {
            Some(
                HttpError::EnvironmentRequestInvalidError(fields)
                | HttpError::EnvironmentAuthInvalidError(fields)
                | HttpError::EnvironmentScopeRequiredError(fields)
                | HttpError::EnvironmentConnectApprovalPendingError(fields)
                | HttpError::EnvironmentResourceNotFoundError(fields)
                | HttpError::EnvironmentInternalError(fields),
            ) => fields.trace_id.clone(),
            _ => None,
        };
        Self {
            http_status: Some(status),
            trace_id,
            ..error
        }
    }

    /// A failed HTTP request to `url`.
    pub fn from_http(error: &HttpRequestError, url: &Url) -> Self {
        match error {
            HttpRequestError::Url(_) => {
                Self::new(FailureReason::Configuration, "Backend URL is invalid.")
            }
            HttpRequestError::Transport(error) if error.is_decode() => Self::new(
                FailureReason::RemoteUnavailable,
                format!("Remote environment endpoint returned an invalid response from {url}."),
            ),
            HttpRequestError::Transport(error) => Self::new(
                FailureReason::Network,
                format!(
                    "Failed to fetch remote environment endpoint {url} ({}).",
                    root_cause(error)
                ),
            ),
            HttpRequestError::Status { status, body } => {
                Self::refused(status.as_u16(), body.as_deref(), url)
            }
        }
    }
}

/// reqwest's own message names only the URL; the reason is at the end of the chain.
fn root_cause(error: &dyn std::error::Error) -> String {
    let mut cause = error;
    while let Some(next) = cause.source() {
        cause = next;
    }
    cause.to_string()
}

/// `orchestrationProtocolCompatibilityError`: why this client can't speak to that server.
pub fn protocol_error(descriptor: &EnvironmentDescriptor) -> Option<ConnectError> {
    let version = descriptor.protocol_version();
    let host = &descriptor.label;
    if version == ORCHESTRATION_PROTOCOL_VERSION {
        return None;
    }
    if version > ORCHESTRATION_PROTOCOL_VERSION {
        return Some(ConnectError::new(
            FailureReason::Unsupported,
            format!(
                "This client is not supported by this server. Update your app or use a compatible release to connect to {host}."
            ),
        ));
    }
    let capabilities = &descriptor.capabilities.extra;
    let updates_itself = capabilities
        .get("serverSelfUpdate")
        .and_then(|how| how.as_str())
        .is_some_and(|how| {
            how != "desktop-managed"
                || capabilities
                    .get("desktopAppUpdate")
                    .is_some_and(|can| can == true)
        });
    Some(ConnectError {
        server_update_required: updates_itself,
        ..ConnectError::new(
            FailureReason::Unsupported,
            format!("This client requires a newer server. Update T3 Code on {host} to connect."),
        )
    })
}

/// Who answers at `base`, within `limit`.
pub async fn describe(base: &Url, limit: Duration) -> Result<EnvironmentDescriptor, ConnectError> {
    let url = &base
        .join(WELL_KNOWN_ENVIRONMENT_PATH)
        .unwrap_or_else(|_| base.clone());
    match timeout(limit, http::fetch_descriptor(base)).await {
        Ok(Ok(descriptor)) => Ok(descriptor),
        Ok(Err(error)) => Err(ConnectError::from_http(&error, url)),
        Err(_) => Err(ConnectError::new(
            FailureReason::Timeout,
            format!(
                "Remote environment endpoint {url} timed out after {}ms.",
                limit.as_millis()
            ),
        )),
    }
}

/// The token goes out only after the address has answered as the expected environment: an address
/// is a hint, and another machine may hold it by now.
async fn verify(
    route: &Route,
    environment_id: &str,
    limit: Duration,
    any_protocol: bool,
) -> Result<(), ConnectError> {
    let descriptor = describe(&route.base_url, limit).await?;
    if descriptor.environment_id != environment_id {
        return Err(ConnectError::new(
            FailureReason::Configuration,
            format!(
                "This address now runs a different T3 Code install ({}, not {environment_id}). Remove this connection and add it again.",
                descriptor.environment_id
            ),
        ));
    }
    if any_protocol {
        return Ok(());
    }
    protocol_error(&descriptor).map_or(Ok(()), Err)
}

async fn open(route: &Route, any_protocol: bool) -> Result<Socket, ConnectError> {
    let base = &route.base_url;
    let invalid = |detail: &str| ConnectError::new(FailureReason::Configuration, detail);
    let mut request = socket_url(base, any_protocol)?
        .as_str()
        .into_client_request()
        .map_err(|_| invalid("Backend URL is invalid."))?;
    if let Some(token) = &route.token {
        let value = format!("Bearer {token}")
            .parse()
            .map_err(|_| invalid("The environment credential is invalid."))?;
        request.headers_mut().insert(AUTHORIZATION, value);
    }
    match timeout(OPEN_TIMEOUT, tokio_tungstenite::connect_async(request)).await {
        Ok(Ok((socket, _))) => Ok(socket),
        Ok(Err(tungstenite::Error::Http(response))) => {
            let body = response
                .body()
                .as_deref()
                .and_then(|body| serde_json::from_slice(body).ok());
            Err(ConnectError::refused(
                response.status().as_u16(),
                body.as_ref(),
                base,
            ))
        }
        Ok(Err(error)) => Err(ConnectError::new(
            FailureReason::Network,
            format!("Failed to fetch remote environment endpoint {base} ({error})."),
        )),
        Err(_) => Err(ConnectError::new(
            FailureReason::Timeout,
            format!(
                "Remote environment endpoint {base} timed out after {}ms.",
                OPEN_TIMEOUT.as_millis()
            ),
        )),
    }
}

pub(crate) struct Opened {
    pub socket: Socket,
    pub route: Url,
    /// Routes that answered but refused this device's sign-in.
    pub refused: Vec<Url>,
}

/// Failures collected over the routes of one attempt.
#[derive(Default)]
struct Failures {
    /// From a host that answered, and may well answer differently next time.
    transient: Option<ConnectError>,
    blocked: Option<ConnectError>,
    /// The address never answered, which can't explain a refusal by another.
    silent: Option<ConnectError>,
    refused: Vec<Url>,
}

impl Failures {
    fn add(&mut self, route: &Route, error: ConnectError) {
        if error.is_refusal() {
            self.refused.push(route.base_url.clone());
        }
        let slot = if error.is_blocked() {
            &mut self.blocked
        } else if matches!(
            error.reason,
            FailureReason::Network | FailureReason::Timeout
        ) {
            &mut self.silent
        } else {
            &mut self.transient
        };
        slot.get_or_insert(error);
    }

    fn into_error(self) -> ConnectError {
        self.transient
            .or(self.blocked)
            .or(self.silent)
            .unwrap_or_else(|| {
                ConnectError::new(
                    FailureReason::Configuration,
                    "This environment has no saved address.",
                )
            })
    }
}

/// Opens a socket over the first saved route that answers as the expected environment.
pub(crate) async fn connect(options: &ConnectOptions) -> Result<Opened, ConnectError> {
    let (routes, any_protocol) = (&options.routes, options.any_protocol);
    let mut failures = Failures::default();
    let environment_id = options.environment_id.as_deref();
    let (Some(environment_id), true) = (environment_id, routes.len() > 1) else {
        for route in routes {
            let result = async {
                if let Some(id) = environment_id {
                    verify(route, id, DESCRIPTOR_TIMEOUT, any_protocol).await?;
                }
                open(route, any_protocol).await
            };
            match result.await {
                Ok(socket) => {
                    return Ok(Opened {
                        socket,
                        route: route.base_url.clone(),
                        refused: failures.refused,
                    });
                }
                Err(error) => failures.add(route, error),
            }
        }
        return Err(failures.into_error());
    };

    let mut checks: FuturesUnordered<_> = routes
        .iter()
        .enumerate()
        .map(|(index, route)| async move {
            (
                index,
                verify(route, environment_id, ROUTE_CHECK_TIMEOUT, any_protocol).await,
            )
        })
        .collect();
    let mut checked: Vec<Option<Result<(), ConnectError>>> = routes.iter().map(|_| None).collect();
    let mut tried = vec![false; routes.len()];
    let head_start = Instant::now() + ROUTE_HEAD_START;
    loop {
        let in_order = Instant::now() < head_start;
        let first = tried.iter().position(|tried| !tried);
        let ready = if in_order {
            first.filter(|&index| checked[index].is_some())
        } else {
            (0..routes.len()).find(|&index| !tried[index] && checked[index].is_some())
        };
        if let Some(index) = ready {
            tried[index] = true;
            let route = &routes[index];
            let result = match checked[index].take() {
                Some(Ok(())) => open(route, any_protocol).await,
                Some(Err(error)) => Err(error),
                None => continue,
            };
            match result {
                Ok(socket) => {
                    return Ok(Opened {
                        socket,
                        route: route.base_url.clone(),
                        refused: failures.refused,
                    });
                }
                // An incompatible server is the same server on every route.
                Err(error) if error.reason == FailureReason::Unsupported => return Err(error),
                Err(error) => failures.add(route, error),
            }
            continue;
        }
        tokio::select! {
            check = checks.next() => match check {
                Some((index, result)) => checked[index] = Some(result),
                None => return Err(failures.into_error()),
            },
            () = sleep_until(head_start), if in_order => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn descriptor(version: Option<u32>, capabilities: serde_json::Value) -> EnvironmentDescriptor {
        serde_json::from_value(json!({
            "environmentId": "env", "label": "Studio", "serverVersion": "1.0.0",
            "platform": {"os": "linux", "arch": "x64"},
            "orchestrationProtocolVersion": version, "capabilities": capabilities,
        }))
        .unwrap()
    }

    #[test]
    fn a_protocol_mismatch_says_which_side_is_old() {
        assert!(protocol_error(&descriptor(Some(2), json!({}))).is_none());
        let newer = protocol_error(&descriptor(Some(3), json!({}))).unwrap();
        assert!(newer.detail.contains("Update your app"));
        let older = protocol_error(&descriptor(None, json!({"serverSelfUpdate": "npm"}))).unwrap();
        assert!(older.detail.contains("Update T3 Code on Studio"));
        assert!(older.server_update_required && older.is_blocked());
        let managed = json!({"serverSelfUpdate": "desktop-managed"});
        assert!(
            !protocol_error(&descriptor(None, managed))
                .unwrap()
                .server_update_required
        );
    }

    #[test]
    fn a_silent_route_never_hides_a_refusal() {
        let route = Route {
            base_url: Url::parse("http://127.0.0.1:1").unwrap(),
            token: None,
        };
        let mut failures = Failures::default();
        failures.add(&route, ConnectError::new(FailureReason::Timeout, "silent"));
        failures.add(
            &route,
            ConnectError::new(FailureReason::Authentication, "refused"),
        );
        assert_eq!(failures.into_error().detail, "refused");
    }
}
