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

/// Appends to the base path the same way the socket URL does, so `https://host/base` serves both
/// `/base/api/...` and `/base/ws`.
pub(crate) fn endpoint(base: &Url, path: &str) -> Result<Url, url::ParseError> {
    let mut url = base.clone();
    let joined = format!(
        "{}/{}",
        url.path().trim_end_matches('/'),
        path.trim_start_matches('/')
    );
    url.set_path(&joined);
    url.set_query(None);
    url.set_fragment(None);
    Ok(url)
}

/// Unauthenticated `GET /.well-known/t3/environment`.
pub async fn fetch_descriptor(base: &Url) -> Result<EnvironmentDescriptor, HttpRequestError> {
    let response = reqwest::get(endpoint(base, WELL_KNOWN_ENVIRONMENT_PATH)?).await?;
    decode(response).await
}

/// `reqwest::Client::new()`, which panics on a machine without CA certificates even where only
/// plain HTTP is spoken. This one trusts nobody there, so an `https:` request fails as an
/// ordinary untrusted-certificate error.
pub fn client() -> reqwest::Client {
    reqwest::Client::builder().build().unwrap_or_else(|_| {
        reqwest::Client::builder()
            .tls_certs_only([])
            .build()
            .expect("an HTTP client that trusts nobody")
    })
}

/// [`client`] for requests that must not end up at another host.
pub(crate) fn direct_client() -> reqwest::Client {
    static CLIENT: std::sync::OnceLock<reqwest::Client> = std::sync::OnceLock::new();
    let build = || {
        let direct = || reqwest::Client::builder().redirect(reqwest::redirect::Policy::none());
        direct().build().unwrap_or_else(|_| {
            direct()
                .tls_certs_only([])
                .build()
                .expect("an HTTP client that trusts nobody")
        })
    };
    CLIENT.get_or_init(build).clone()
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
    let response = client()
        .post(endpoint(base, OAUTH_TOKEN_PATH)?)
        .form(&request)
        .send()
        .await?;
    decode(response).await
}

/// `GET /api/auth/session` with a bearer token: who the token is and which scopes it holds.
pub async fn auth_session(base: &Url, token: &str) -> Result<AuthSessionState, HttpRequestError> {
    let response = client()
        .get(endpoint(base, AUTH_SESSION_PATH)?)
        .bearer_auth(token)
        .send()
        .await?;
    decode(response).await
}

/// An authenticated `POST` to an `/api/auth/...` endpoint (`revokeClient`, `revokeOtherClients`,
/// `revokePairingLink`, `pairingCredential`), returning its JSON body.
pub async fn post_json(
    base: &Url,
    token: &str,
    path: &str,
    body: &serde_json::Value,
) -> Result<serde_json::Value, HttpRequestError> {
    let response = client()
        .post(endpoint(base, path)?)
        .bearer_auth(token)
        .json(body)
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn endpoints_keep_the_base_path() {
        let base = Url::parse("https://host/base").unwrap();
        assert_eq!(
            endpoint(&base, "/api/auth/session").unwrap().as_str(),
            "https://host/base/api/auth/session"
        );
        let root = Url::parse("http://127.0.0.1:3773/").unwrap();
        assert_eq!(
            endpoint(&root, "/oauth/token").unwrap().as_str(),
            "http://127.0.0.1:3773/oauth/token"
        );
    }
}
