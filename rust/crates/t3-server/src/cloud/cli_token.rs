//! The command line's sign-in to T3 Connect (`cloud/CliTokenManager.ts`): the stored tokens and
//! their refresh, the browser sign-in that ends on this machine and the one with a code.

use std::sync::Arc;
use std::time::Duration;

use axum::extract::RawQuery;
use axum::http::StatusCode;
use axum::http::header::CONTENT_TYPE;
use axum::response::{IntoResponse as _, Response};
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};
use tokio::sync::mpsc;

use super::public_config::{self, LOOPBACK_PORT, LOOPBACK_REDIRECT_URI, OAUTH_SCOPES, OAuth};
use crate::secrets::SecretStore;
use crate::time;

const OAUTH_TOKEN: &str = "cloud-cli-oauth-token";
const REFRESH_EARLY_MS: f64 = 5.0 * 60_000.0;
/// A stalled request holds the lock, and with it every other use of the sign-in.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);
const CALLBACK_TIMEOUT: Duration = Duration::from_secs(600);
const DEVICE_CODE_GRANT: &str = "urn:ietf:params:oauth:grant-type:device_code";
/// RFC 8628: the interval when the server names none, and what `slow_down` adds to it.
const DEVICE_INTERVAL: Duration = Duration::from_secs(5);
const SLOW_DOWN: Duration = Duration::from_secs(5);
const AUTHORIZATION_COMPLETE: &str = include_str!("authorization_complete.html");

/// `PersistedToken`. It has no `Debug`, so that it cannot end up in a log.
#[derive(Clone)]
pub struct Token {
    pub access_token: String,
    refresh_token: String,
    expires_at_ms: f64,
    pub identity: Option<String>,
}

impl Token {
    fn parse(bytes: &[u8]) -> Option<Self> {
        let token: Value = serde_json::from_slice(bytes).ok()?;
        Some(Self {
            access_token: token["accessToken"].as_str()?.to_owned(),
            refresh_token: token["refreshToken"].as_str()?.to_owned(),
            expires_at_ms: token["expiresAtEpochMs"].as_f64()?,
            identity: match token.get("identity") {
                None => None,
                Some(identity) => Some(identity.as_str()?.to_owned()),
            },
        })
    }

    fn encode(&self) -> String {
        let whole = self.expires_at_ms.fract() == 0.0;
        let mut token = json!({
            "accessToken": self.access_token,
            "refreshToken": self.refresh_token,
            "expiresAtEpochMs": if whole {
                json!(self.expires_at_ms as i64)
            } else {
                json!(self.expires_at_ms)
            },
        });
        if let Some(identity) = &self.identity {
            token["identity"] = json!(identity);
        }
        token.to_string()
    }

    /// `readTokenResponse`.
    fn from_response(body: &Value, refresh_token: &str) -> Option<Self> {
        let optional = |name: &str| match body.get(name) {
            None => Some(None),
            Some(value) => value.as_str().map(Some),
        };
        body["token_type"].as_str()?;
        let id_token = optional("id_token")?;
        Some(Self {
            access_token: body["access_token"].as_str()?.to_owned(),
            refresh_token: optional("refresh_token")?
                .unwrap_or(refresh_token)
                .to_owned(),
            expires_at_ms: time::now_ms() as f64 + body["expires_in"].as_f64()? * 1000.0,
            identity: id_token.and_then(identity_of),
        })
    }
}

/// `idTokenIdentity`: who signed in, for display only, so nothing is verified.
fn identity_of(id_token: &str) -> Option<String> {
    let payload = id_token.split('.').nth(1).filter(|it| !it.is_empty())?;
    let claims = URL_SAFE_NO_PAD.decode(payload.trim_end_matches('=')).ok()?;
    let claims: Value = serde_json::from_slice(&claims).ok()?;
    let names = ["email", "preferred_username", "sub"];
    if !claims.is_object()
        || names
            .iter()
            .any(|name| claims.get(name).is_some_and(|value| !value.is_string()))
    {
        return None;
    }
    names
        .iter()
        .filter_map(|name| claims[name].as_str())
        .find(|value| !value.is_empty())
        .map(str::to_owned)
}

#[derive(Debug, thiserror::Error)]
pub enum TokenError {
    #[error("Could not remove the stored T3 Connect CLI credential.")]
    Removal,
    #[error("{}", refresh_message(*.status, .code.as_deref()))]
    Refresh {
        status: Option<u16>,
        code: Option<String>,
    },
    #[error("Could not read the stored T3 Connect CLI credential.")]
    Read,
    #[error("Could not authorize the T3 Connect CLI.")]
    Authorization { cause: String },
    #[error("Timed out waiting for T3 Connect authorization.")]
    Timeout { cause: Option<String> },
    #[error("T3 Connect authorization was denied in the browser.")]
    Denied,
    /// The user left the prompt.
    #[error("")]
    Quit,
}

/// `isPermanentRefreshStatus`: only signing in again helps.
fn is_permanent(status: Option<u16>) -> bool {
    status.is_some_and(|status| (400..500).contains(&status) && status != 408 && status != 429)
}

fn refresh_message(status: Option<u16>, code: Option<&str>) -> String {
    let message = "Could not refresh the T3 Connect CLI credential";
    if is_permanent(status) {
        let code = code.map_or_else(String::new, |code| format!(" (OAuth error: {code})"));
        format!("{message}{code}. Run `t3 connect login` to authorize again.")
    } else {
        format!("{message}.")
    }
}

impl TokenError {
    pub fn requires_login(&self) -> bool {
        matches!(self, Self::Refresh { status, .. } if is_permanent(*status))
    }

    /// What the command line prints below the message, in the words of Node's error.
    pub fn cause(&self) -> Option<&str> {
        match self {
            Self::Authorization { cause } => Some(cause),
            Self::Timeout { cause } => cause.as_deref(),
            _ => None,
        }
    }

    fn authorization(cause: impl Into<String>) -> Self {
        Self::Authorization {
            cause: cause.into(),
        }
    }
}

/// How a call of the token endpoint failed: with an answer of the server, or with none.
enum ExchangeError {
    Status(u16, Value),
    Failed(String),
}

fn bad_status(status: u16, url: &str) -> String {
    format!("HttpClientError: StatusCode: non 2xx status code ({status} POST {url})")
}

fn no_answer(url: &str) -> String {
    format!("HttpClientError: Transport error (POST {url})")
}

/// Why the body of a success is not what it should be.
fn bad_body(status: u16, url: &str, body: &Value) -> String {
    if body.is_null() {
        format!("HttpClientError: Decode error ({status} POST {url})")
    } else {
        "SchemaError: Expected string".into()
    }
}

/// What a prompt shows for the sign-in with a code.
pub struct DevicePrompt {
    pub verification_uri: String,
    pub verification_uri_complete: Option<String>,
    pub user_code: String,
    pub expires_in: Duration,
}

/// What the user does while the browser sign-in waits.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LoginAction {
    OpenBrowser,
    Headless,
}

pub enum Login {
    Authorized(Token),
    HeadlessRequested,
}

pub struct TokenManager {
    secrets: Arc<SecretStore>,
    http: reqwest::Client,
    one: Arc<tokio::sync::Mutex<()>>,
}

fn random(length: usize) -> Result<String, TokenError> {
    let mut bytes = vec![0; length];
    getrandom::fill(&mut bytes).map_err(|error| TokenError::authorization(error.to_string()))?;
    Ok(URL_SAFE_NO_PAD.encode(bytes))
}

impl TokenManager {
    pub fn new(secrets: Arc<SecretStore>, http: reqwest::Client) -> Self {
        Self {
            secrets,
            http,
            one: Arc::default(),
        }
    }

    fn read(secrets: &SecretStore) -> Result<Option<Token>, TokenError> {
        match secrets.get(OAUTH_TOKEN) {
            Ok(None) => Ok(None),
            Ok(Some(bytes)) => Token::parse(&bytes).map(Some).ok_or(TokenError::Read),
            Err(_) => Err(TokenError::Read),
        }
    }

    pub async fn has_credential(&self) -> Result<bool, TokenError> {
        let _one = self.one.lock().await;
        Self::read(&self.secrets).map(|token| token.is_some())
    }

    pub async fn clear(&self) -> Result<(), TokenError> {
        let _one = self.one.lock().await;
        self.secrets
            .remove(OAUTH_TOKEN)
            .map_err(|_| TokenError::Removal)
    }

    pub async fn store(&self, token: &Token) -> Result<(), TokenError> {
        let _one = self.one.lock().await;
        self.persist(token)
    }

    fn persist(&self, token: &Token) -> Result<(), TokenError> {
        self.secrets
            .set(OAUTH_TOKEN, token.encode().as_bytes())
            .map_err(|error| TokenError::authorization(error.to_string()))
    }

    /// `getExisting`: the stored token, refreshed when it is about to expire. The refresh goes on
    /// when its caller goes away: the server may already have replaced the refresh token.
    pub async fn existing(&self) -> Result<Option<Token>, TokenError> {
        let refresh_failed = || TokenError::Refresh {
            status: None,
            code: None,
        };
        let one = self.one.clone().lock_owned().await;
        let Some(token) = Self::read(&self.secrets).map_err(|_| refresh_failed())? else {
            return Ok(None);
        };
        if token.expires_at_ms - REFRESH_EARLY_MS > time::now_ms() as f64 {
            return Ok(Some(token));
        }
        let (secrets, http) = (self.secrets.clone(), self.http.clone());
        let refreshed = tokio::spawn(async move {
            let _one = one;
            let oauth = public_config::oauth().map_err(|_| refresh_failed())?;
            let params = [
                ("grant_type", "refresh_token"),
                ("refresh_token", &token.refresh_token),
                ("client_id", &oauth.client_id),
            ];
            let exchanged = exchange(&http, &oauth, &params, &token.refresh_token).await;
            let mut refreshed = exchanged.map_err(|error| match error {
                ExchangeError::Status(status, body) => TokenError::Refresh {
                    status: Some(status),
                    code: is_permanent(Some(status))
                        .then(|| known_refresh_error(&body))
                        .flatten(),
                },
                ExchangeError::Failed(_) => refresh_failed(),
            })?;
            refreshed.identity = refreshed.identity.or(token.identity);
            secrets
                .set(OAUTH_TOKEN, refreshed.encode().as_bytes())
                .map_err(|_| refresh_failed())?;
            Ok(Some(refreshed))
        });
        refreshed.await.expect("token refresh panicked")
    }

    /// `get`: the stored token, or a new one from a sign-in in the browser. `show` gets the prompt
    /// and `open` the address once the user asks for it.
    pub async fn get(
        &self,
        show: impl Fn(&str),
        open: impl Fn(&str) -> bool,
        actions: impl FnOnce() -> mpsc::UnboundedReceiver<LoginAction>,
    ) -> Result<Login, TokenError> {
        if let Ok(Some(token)) = self.existing().await {
            return Ok(Login::Authorized(token));
        }
        let _one = self.one.lock().await;
        let login = self.login(show, open, actions).await?;
        if let Login::Authorized(token) = &login {
            self.persist(token)?;
        }
        Ok(login)
    }

    /// The sign-in whose last step is a request to this machine.
    async fn login(
        &self,
        show: impl Fn(&str),
        open: impl Fn(&str) -> bool,
        actions: impl FnOnce() -> mpsc::UnboundedReceiver<LoginAction>,
    ) -> Result<Login, TokenError> {
        let oauth = public_config::oauth().map_err(TokenError::authorization)?;
        let hosted_app = public_config::hosted_app_url().map_err(TokenError::authorization)?;
        let verifier = random(32)?;
        let challenge = URL_SAFE_NO_PAD.encode(Sha256::digest(&verifier));
        let state = random(16)?;
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", LOOPBACK_PORT))
            .await
            .map_err(|error| TokenError::authorization(error.to_string()))?;
        let (send_code, mut codes) = mpsc::unbounded_channel();
        let expected = state.clone();
        let callback = move |RawQuery(query): RawQuery| {
            let code = callback_code(query.as_deref().unwrap_or_default(), &expected);
            let answer = finish_callback(code, &send_code);
            async move { answer }
        };
        let app = axum::Router::new().route("/callback", axum::routing::get(callback));
        let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
        let server = tokio::spawn(async move {
            axum::serve(listener, app)
                .with_graceful_shutdown(async move {
                    let _ = stopped.await;
                })
                .await
        });
        let fragment = url::form_urlencoded::Serializer::new(String::new())
            .append_pair("state", &state)
            .append_pair("challenge", &challenge)
            .append_pair("port", &LOOPBACK_PORT.to_string())
            .finish();
        let address = format!("{hosted_app}/connect#{fragment}");
        show(&loopback_prompt(&address));
        let mut actions = actions();
        let deadline = tokio::time::Instant::now() + CALLBACK_TIMEOUT;
        let outcome = loop {
            tokio::select! {
                biased;
                Some(code) = codes.recv() => break Ok(Some(code)),
                () = tokio::time::sleep_until(deadline) => break Err(TokenError::Timeout { cause: None }),
                action = actions.recv() => match action {
                    None => break Err(TokenError::Quit),
                    Some(LoginAction::Headless) => break Ok(None),
                    Some(LoginAction::OpenBrowser) => if !open(&address) {
                        eprintln!(
                            "Could not open a browser on this device. Open the URL above manually, or press {} to switch to headless mode.",
                            bold("H")
                        );
                    },
                },
            }
        };
        drop(actions);
        let _ = stop.send(());
        // The page the browser is still loading may finish; its open connection may not hold this up.
        let abort = server.abort_handle();
        if tokio::time::timeout(Duration::from_secs(1), server)
            .await
            .is_err()
        {
            abort.abort();
        }
        let Some(code) = outcome? else {
            return Ok(Login::HeadlessRequested);
        };
        let params = [
            ("grant_type", "authorization_code"),
            ("code", &code),
            ("redirect_uri", LOOPBACK_REDIRECT_URI),
            ("client_id", &oauth.client_id),
            ("code_verifier", &verifier),
        ];
        exchange(&self.http, &oauth, &params, "")
            .await
            .map(Login::Authorized)
            .map_err(|error| {
                TokenError::authorization(match error {
                    ExchangeError::Status(status, _) => bad_status(status, &oauth.token_endpoint),
                    ExchangeError::Failed(cause) => cause,
                })
            })
    }

    /// `deviceAuthorizationLogin`: the sign-in with a code on any device. The caller stores it.
    pub async fn device_login(&self, show: impl Fn(&DevicePrompt)) -> Result<Token, TokenError> {
        let oauth = public_config::oauth().map_err(TokenError::authorization)?;
        let request = [
            ("client_id", oauth.client_id.as_str()),
            ("scope", OAUTH_SCOPES),
        ];
        let endpoint = &oauth.device_authorization_endpoint;
        let (status, body) =
            tokio::time::timeout(REQUEST_TIMEOUT, post_form(&self.http, endpoint, &request))
                .await
                .ok()
                .flatten()
                .ok_or_else(|| TokenError::authorization(no_answer(endpoint)))?;
        if !(200..300).contains(&status) {
            return Err(TokenError::authorization(bad_status(status, endpoint)));
        }
        let (device_code, interval, prompt) = decode_device_authorization(&body)
            .ok_or_else(|| TokenError::authorization(bad_body(status, endpoint, &body)))?;
        show(&prompt);
        tokio::time::timeout(
            prompt.expires_in,
            self.poll_device_token(&oauth, &device_code, interval),
        )
        .await
        .unwrap_or(Err(TokenError::Timeout { cause: None }))
    }

    async fn poll_device_token(
        &self,
        oauth: &OAuth,
        device_code: &str,
        mut interval: Duration,
    ) -> Result<Token, TokenError> {
        let request = [
            ("grant_type", DEVICE_CODE_GRANT),
            ("device_code", device_code),
            ("client_id", &oauth.client_id),
        ];
        loop {
            tokio::time::sleep(interval).await;
            let polled = tokio::time::timeout(
                REQUEST_TIMEOUT,
                post_form(&self.http, &oauth.token_endpoint, &request),
            );
            // The code stays valid through a lost connection, so only a longer wait follows.
            let Some((status, body)) = polled.await.ok().flatten().filter(|it| it.0 < 500) else {
                interval += SLOW_DOWN;
                continue;
            };
            if (200..300).contains(&status) {
                return Token::from_response(&body, "").ok_or_else(|| {
                    TokenError::authorization(bad_body(status, &oauth.token_endpoint, &body))
                });
            }
            let description = body.get("error_description");
            let error = body["error"]
                .as_str()
                .filter(|_| description.is_none_or(Value::is_string));
            match error {
                Some("authorization_pending") => {}
                Some("slow_down") => interval += SLOW_DOWN,
                Some("expired_token") => {
                    let mut answer = json!({"error": "expired_token"});
                    if let Some(description) = description {
                        answer["error_description"] = description.clone();
                    }
                    let cause = Some(format!("Error: {answer}"));
                    return Err(TokenError::Timeout { cause });
                }
                Some("access_denied") => return Err(TokenError::Denied),
                Some(error) => {
                    let cause = description.and_then(Value::as_str).unwrap_or(error);
                    return Err(TokenError::authorization(format!("Error: {cause}")));
                }
                None => {
                    let cause = bad_status(status, &oauth.token_endpoint);
                    return Err(TokenError::authorization(cause));
                }
            }
        }
    }
}

fn decode_device_authorization(body: &Value) -> Option<(String, Duration, DevicePrompt)> {
    let plain = |name: &str| body[name].as_str().map(str::to_owned);
    let seconds = |value: &Value| Duration::try_from_secs_f64(value.as_f64()?.max(0.0)).ok();
    let prompt = DevicePrompt {
        verification_uri: plain("verification_uri")?,
        verification_uri_complete: match body.get("verification_uri_complete") {
            None => None,
            Some(uri) => Some(uri.as_str()?.to_owned()),
        },
        user_code: plain("user_code")?,
        expires_in: seconds(&body["expires_in"])?,
    };
    let interval = match body.get("interval") {
        None => DEVICE_INTERVAL,
        Some(interval) => seconds(interval)?,
    };
    Some((plain("device_code")?, interval, prompt))
}

/// `OAuthRefreshErrorCode`: the codes worth showing; anything else could quote the request.
fn known_refresh_error(body: &Value) -> Option<String> {
    let code = body["error"].as_str()?;
    matches!(
        code,
        "invalid_grant"
            | "invalid_client"
            | "unauthorized_client"
            | "unsupported_grant_type"
            | "invalid_request"
            | "invalid_scope"
            | "access_denied"
    )
    .then(|| code.to_owned())
}

/// The answer to a form, whatever its status; `None` when the server gave none.
async fn post_form(
    http: &reqwest::Client,
    url: &str,
    params: &[(&str, &str)],
) -> Option<(u16, Value)> {
    let form = url::form_urlencoded::Serializer::new(String::new())
        .extend_pairs(params)
        .finish();
    let response = http
        .post(url)
        .header("accept", "*/*")
        .header("content-type", "application/x-www-form-urlencoded")
        .body(form)
        .send()
        .await
        .ok()?;
    let status = response.status().as_u16();
    // The status decides even when the body stalls or is not JSON.
    let body = response.bytes().await.unwrap_or_default();
    Some((status, serde_json::from_slice(&body).unwrap_or_default()))
}

async fn exchange(
    http: &reqwest::Client,
    oauth: &OAuth,
    params: &[(&str, &str)],
    refresh_token: &str,
) -> Result<Token, ExchangeError> {
    let answer = post_form(http, &oauth.token_endpoint, params);
    match tokio::time::timeout(REQUEST_TIMEOUT, answer).await {
        Err(_) | Ok(None) => Err(ExchangeError::Failed(no_answer(&oauth.token_endpoint))),
        Ok(Some((status, body))) if (200..300).contains(&status) => {
            Token::from_response(&body, refresh_token).ok_or_else(|| {
                ExchangeError::Failed(bad_body(status, &oauth.token_endpoint, &body))
            })
        }
        Ok(Some((status, body))) => Err(ExchangeError::Status(status, body)),
    }
}

fn callback_code(query: &str, state: &str) -> Option<String> {
    let param = |name: &str| {
        url::form_urlencoded::parse(query.as_bytes())
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.into_owned())
    };
    param("code").filter(|code| !code.is_empty() && param("state").as_deref() == Some(state))
}

fn finish_callback(code: Option<String>, codes: &mpsc::UnboundedSender<String>) -> Response {
    match code {
        None => (
            StatusCode::BAD_REQUEST,
            [(CONTENT_TYPE, "text/plain")],
            "Invalid T3 Connect authorization callback.",
        )
            .into_response(),
        Some(code) => {
            let _ = codes.send(code);
            ([(CONTENT_TYPE, "text/html")], authorization_complete()).into_response()
        }
    }
}

/// `renderLoopbackAuthorizationCompleteHtml`.
fn authorization_complete() -> String {
    let (stage, brand) = match option_env!("T3CODE_BUILD_CHANNEL") {
        Some("nightly") => ("nightly", "T3 Code (Nightly)"),
        Some("latest") => ("latest", "T3 Code"),
        _ => ("dev", "T3 Code (Dev)"),
    };
    AUTHORIZATION_COMPLETE
        .replace("{stage}", stage)
        .replace("{stage_brand}", brand)
}

fn bold(text: &str) -> String {
    format!("\x1b[1m{text}\x1b[22m")
}

/// `formatLoopbackAuthorizationPrompt`.
fn loopback_prompt(address: &str) -> String {
    format!(
        "Open this URL to authorize T3 Connect:\n  {address}\n\nPress {} to open it in your \
         browser.\nNo browser on this device? Press {} to switch to headless mode.",
        bold("Enter"),
        bold("H")
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_expected_callback_yields_a_code() {
        assert_eq!(
            callback_code("code=a%2Bb&state=s", "s").as_deref(),
            Some("a+b")
        );
        for query in ["", "code=a", "code=&state=s", "code=a&state=t", "state=s"] {
            assert_eq!(callback_code(query, "s"), None, "{query}");
        }
    }

    #[test]
    fn a_refused_refresh_names_only_known_errors() {
        let refused = |status, body| TokenError::Refresh {
            status: Some(status),
            code: known_refresh_error(&body),
        };
        let error = refused(400, json!({"error": "invalid_grant"}));
        assert!(error.requires_login());
        assert_eq!(
            error.to_string(),
            "Could not refresh the T3 Connect CLI credential (OAuth error: invalid_grant). Run \
             `t3 connect login` to authorize again."
        );
        let odd = refused(400, json!({"error": "refresh token abc is unknown"}));
        assert!(!odd.to_string().contains("abc"));
        assert!(!refused(429, json!({})).requires_login());
    }
}
