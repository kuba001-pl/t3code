//! HTTP side of a T3 server: discovery and pairing.

use reqwest::StatusCode;
use t3_protocol::http::{
    AUTH_SESSION_PATH, AuthSessionState, EnvironmentDescriptor, HttpError, OAUTH_TOKEN_PATH,
    TokenExchangeRequest, TokenResponse, WELL_KNOWN_ENVIRONMENT_PATH,
};
use url::Url;

#[derive(Debug, thiserror::Error)]
pub enum HttpRequestError {
    #[error("invalid server URL: {0}")]
    Url(#[from] url::ParseError),
    #[error("request failed: {0}")]
    Transport(#[from] reqwest::Error),
    #[error("HTTP {status}: {body:?}")]
    Status {
        status: StatusCode,
        body: Option<Box<HttpError>>,
    },
}

fn endpoint(base: &Url, path: &str) -> Result<Url, url::ParseError> {
    base.join(path.trim_start_matches('/'))
}

/// Unauthenticated `GET /.well-known/t3/environment`.
pub async fn fetch_descriptor(base: &Url) -> Result<EnvironmentDescriptor, HttpRequestError> {
    let response = reqwest::get(endpoint(base, WELL_KNOWN_ENVIRONMENT_PATH)?).await?;
    decode(response).await
}

/// Exchanges a pairing credential (the `token=` fragment of a pairing link) for a bearer token.
pub async fn pair(
    base: &Url,
    credential: &str,
    client_label: Option<&str>,
) -> Result<TokenResponse, HttpRequestError> {
    let mut request = TokenExchangeRequest::pairing(credential);
    request.client_label = client_label.map(str::to_owned);
    request.client_device_type = Some("desktop".into());
    let response = reqwest::Client::new()
        .post(endpoint(base, OAUTH_TOKEN_PATH)?)
        .form(&request)
        .send()
        .await?;
    decode(response).await
}

/// `GET /api/auth/session` with a bearer token: who the token is and which scopes it holds.
pub async fn auth_session(base: &Url, token: &str) -> Result<AuthSessionState, HttpRequestError> {
    let response = reqwest::Client::new()
        .get(endpoint(base, AUTH_SESSION_PATH)?)
        .bearer_auth(token)
        .send()
        .await?;
    decode(response).await
}

async fn decode<T: serde::de::DeserializeOwned>(
    response: reqwest::Response,
) -> Result<T, HttpRequestError> {
    let status = response.status();
    if status.is_success() {
        return Ok(response.json().await?);
    }
    let body = response.json().await.ok().map(Box::new);
    Err(HttpRequestError::Status { status, body })
}
