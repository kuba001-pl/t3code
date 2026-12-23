//! Signing in to GitHub through the T3 Code for GitHub app (`GitHubAppSignIn.ts`,
//! `GitHubAppAccess.ts`): the device flow, its session kept in settings and refreshed ahead of
//! expiry, and which repositories the app's installations reach. Off unless
//! `T3CODE_FEATURE_FLAGS` names the app's `github_app_client_id`.

use std::collections::{HashMap, HashSet};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use tokio::sync::watch;

use super::{Credential, GitHubError, Request, Source};
use crate::SharedState;
use crate::time::now_ms;

/// `APP_SIGN_IN.appName`.
pub const NAME: &str = "T3 Code for GitHub";
/// `APP_SIGN_IN.hosts`.
const HOST: &str = "github.com";
const REQUEST_TIMEOUT: Duration = Duration::from_secs(15);
const REFRESH_MARGIN_MS: i64 = 5 * 60_000;
const PAGE_SIZE: usize = 100;
const MAX_PAGES: usize = 10;
const COVERAGE_TTL: Duration = Duration::from_secs(2 * 60);
const COVERAGE_FAILURE_TTL: Duration = Duration::from_secs(30);

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct AppSession {
    access_token: String,
    access_token_expires_at: Option<i64>,
    refresh_token: Option<String>,
    refresh_token_expires_at: Option<i64>,
}

impl AppSession {
    fn from_answer(answer: &Value) -> Option<AppSession> {
        let expires = |key: &str| {
            answer[key]
                .as_f64()
                .map(|seconds| now_ms() + (seconds * 1_000.0) as i64)
        };
        Some(AppSession {
            access_token: answer["access_token"].as_str()?.to_owned(),
            access_token_expires_at: expires("expires_in"),
            refresh_token: answer["refresh_token"].as_str().map(str::to_owned),
            refresh_token_expires_at: expires("refresh_token_expires_in"),
        })
    }

    fn is_fresh(&self, now: i64) -> bool {
        self.access_token_expires_at
            .is_none_or(|at| now < at - REFRESH_MARGIN_MS)
    }
}

/// How a sign-in ended, or none while GitHub waits for the user.
type Outcome = Option<Result<(), Value>>;

struct Pending {
    outcome: watch::Sender<Outcome>,
    poll: tokio::task::AbortHandle,
}

impl Pending {
    fn end(&self, error: Value) {
        settle(&self.outcome, Err(error));
        self.poll.abort();
    }
}

fn settle(outcome: &watch::Sender<Outcome>, result: Result<(), Value>) {
    outcome.send_if_modified(|current| {
        let open = current.is_none();
        if open {
            *current = Some(result);
        }
        open
    });
}

/// Accounts that installed the app for all repositories, and repositories listed one by one.
struct Coverage {
    accounts: HashSet<String>,
    repositories: HashSet<String>,
}

enum Reach {
    Covered,
    NotCovered,
    SignedOut,
    /// GitHub could not list the installations just now.
    Unknown,
}

/// `None` while signed out.
type KnownCoverage = (Instant, Result<Option<Coverage>, ()>);

struct App {
    client_id: String,
    state: SharedState,
    /// Tokens GitHub refused before they expired.
    refused: Mutex<HashSet<String>>,
    refreshing: tokio::sync::Mutex<()>,
    pending: Mutex<HashMap<String, Pending>>,
    coverage: tokio::sync::Mutex<HashMap<String, KnownCoverage>>,
}

static APP: OnceLock<App> = OnceLock::new();

/// Turns the app sign-in on when the server is configured with the app's client ID.
pub fn start(state: &SharedState) {
    if let Some(client_id) = crate::server_config::github_app_client_id() {
        let _ = APP.set(App {
            client_id,
            state: state.clone(),
            refused: Default::default(),
            refreshing: Default::default(),
            pending: Default::default(),
            coverage: Default::default(),
        });
    }
}

pub fn enabled() -> bool {
    APP.get().is_some()
}

fn normalized(host: &str) -> String {
    host.trim().to_lowercase()
}

fn sign_in_error(host: &str, reason: &str, detail: impl Into<String>) -> Value {
    json!({
        "_tag": "SourceControlSignInError",
        "provider": "github",
        "host": host,
        "reason": reason,
        "detail": detail.into(),
    })
}

impl App {
    fn sign_ins(&self) -> Map<String, Value> {
        self.state
            .host
            .settings
            .saved_hydrated()
            .get("sourceControlHosts")
            .and_then(|hosts| hosts["github"]["signIns"].as_object().cloned())
            .unwrap_or_default()
    }

    fn session(&self, host: &str) -> Option<AppSession> {
        serde_json::from_str(self.sign_ins().get(host)?.as_str()?).ok()
    }

    async fn write_session(
        &self,
        host: &str,
        session: Option<&AppSession>,
    ) -> Result<(), crate::host::settings::SettingsError> {
        let mut sign_ins = self.sign_ins();
        match session {
            Some(session) => {
                let encoded = serde_json::to_string(session).expect("plain fields");
                sign_ins.insert(host.to_owned(), json!(encoded));
            }
            None => {
                sign_ins.remove(host);
            }
        }
        let patch = json!({"sourceControlHosts": {"github": {"signIns": sign_ins}}});
        let patch = patch.as_object().expect("object");
        self.state
            .host
            .settings
            .update(patch, None)
            .await
            .map(|_| ())
    }

    /// Writes `next` only while the stored session is still the one a refresh started from, so a
    /// sign-out or a newer sign-in during the request is not undone.
    async fn replace_session(
        &self,
        host: &str,
        from: &AppSession,
        next: Option<&AppSession>,
    ) -> Result<bool, crate::host::settings::SettingsError> {
        if self
            .session(host)
            .is_none_or(|current| current.access_token != from.access_token)
        {
            return Ok(false);
        }
        self.write_session(host, next).await?;
        Ok(true)
    }

    async fn post_form(
        &self,
        host: &str,
        path: &str,
        fields: &[(&str, &str)],
    ) -> Result<Value, Value> {
        let body = url::form_urlencoded::Serializer::new(String::new())
            .append_pair("client_id", &self.client_id)
            .extend_pairs(fields)
            .finish();
        let (client, over_socket) = super::http_client().await;
        let url = super::wire_url(&format!("https://{host}{path}"), *over_socket);
        let failed = |error: reqwest::Error| {
            let what = match error.status() {
                Some(status) => {
                    let code = status.as_u16();
                    format!("StatusCode: non 2xx status code ({code} POST {url})")
                }
                None if error.is_decode() => format!("Decode error (200 POST {url})"),
                None => format!("Transport error (POST {url})"),
            };
            json!({"name": "HttpClientError", "message": what})
        };
        let response = client
            .post(&url)
            .timeout(REQUEST_TIMEOUT)
            .header("accept", "application/json")
            .header("user-agent", "t3code")
            .header("content-type", "application/x-www-form-urlencoded")
            .body(body)
            .send()
            .await
            .and_then(reqwest::Response::error_for_status)
            .map_err(failed)?;
        let answer: Value = response.json().await.map_err(failed)?;
        if answer.is_object() {
            Ok(answer)
        } else {
            Err(json!({"name": "Error", "message": "GitHub's answer was not an object."}))
        }
    }

    /// `None` once GitHub no longer honours the session.
    async fn refresh(
        &self,
        host: &str,
        session: &AppSession,
    ) -> Result<Option<String>, GitHubError> {
        let refresh_token = session.refresh_token.as_ref().filter(|_| {
            session
                .refresh_token_expires_at
                .is_none_or(|at| at > now_ms())
        });
        let Some(refresh_token) = refresh_token else {
            let _ = self.replace_session(host, session, None).await;
            return Ok(None);
        };
        let failed = |cause: Value| GitHubError::AppSession {
            host: host.to_owned(),
            cause,
        };
        let answer = self
            .post_form(
                host,
                "/login/oauth/access_token",
                &[
                    ("grant_type", "refresh_token"),
                    ("refresh_token", refresh_token),
                ],
            )
            .await
            .map_err(failed)?;
        let error = answer["error"].as_str();
        if let Some(error @ ("bad_refresh_token" | "incorrect_client_credentials")) = error {
            eprintln!("GitHub refused the app sign-in refresh for {host} ({error}); signing out.");
            let _ = self.replace_session(host, session, None).await;
            return Ok(None);
        }
        let Some(next) = AppSession::from_answer(&answer) else {
            let reason = error.unwrap_or("no token");
            let message = format!("GitHub did not refresh the sign-in ({reason}).");
            return Err(failed(json!({"name": "Error", "message": message})));
        };
        // GitHub has retired the old pair, so an unsaved new one is still the only usable token.
        for attempt in 0.. {
            match self.replace_session(host, session, Some(&next)).await {
                Ok(true) => break,
                // Signed out or signed in again meanwhile: serve whatever is stored now.
                Ok(false) => return Ok(self.session(host).map(|current| current.access_token)),
                Err(_) if attempt < 2 => tokio::time::sleep(Duration::from_millis(250)).await,
                Err(_) => {
                    eprintln!("Could not save the refreshed app sign-in; using it unsaved.");
                    break;
                }
            }
        }
        Ok(Some(next.access_token))
    }

    fn is_refused(&self, token: &str) -> bool {
        self.refused.lock().expect("refused").contains(token)
    }

    async fn token(&self, host: &str) -> Result<Option<String>, GitHubError> {
        let usable = |session: &AppSession| {
            session.is_fresh(now_ms()) && !self.is_refused(&session.access_token)
        };
        match self.session(host) {
            None => return Ok(None),
            Some(session) if usable(&session) => return Ok(Some(session.access_token)),
            Some(_) => {}
        }
        let _refreshing = self.refreshing.lock().await;
        // Another request may have refreshed while this one queued.
        let Some(session) = self.session(host) else {
            return Ok(None);
        };
        if usable(&session) {
            return Ok(Some(session.access_token));
        }
        match self.refresh(host, &session).await {
            // A refresh ahead of expiry that fails leaves the still-valid token in use.
            Err(error) => {
                let valid = !self.is_refused(&session.access_token)
                    && session
                        .access_token_expires_at
                        .is_none_or(|at| now_ms() < at);
                if valid {
                    Ok(Some(session.access_token))
                } else {
                    Err(error)
                }
            }
            refreshed => refreshed,
        }
    }

    async fn poll(
        &self,
        host: &str,
        device_code: &str,
        expires_at: i64,
        mut interval: f64,
    ) -> Result<(), Value> {
        let expired = || sign_in_error(host, "expired", "The sign-in code expired. Start again.");
        loop {
            tokio::time::sleep(Duration::from_secs_f64(interval.max(0.0))).await;
            if now_ms() >= expires_at {
                return Err(expired());
            }
            // A dropped poll is retried on the next tick; the code stays valid until it expires.
            let Ok(answer) = self
                .post_form(
                    host,
                    "/login/oauth/access_token",
                    &[
                        ("device_code", device_code),
                        ("grant_type", "urn:ietf:params:oauth:grant-type:device_code"),
                    ],
                )
                .await
            else {
                continue;
            };
            if let Some(session) = AppSession::from_answer(&answer) {
                return self
                    .write_session(host, Some(&session))
                    .await
                    .map_err(|error| {
                        let mut refused =
                            sign_in_error(host, "failed", "The server could not save the sign-in.");
                        let path = self.state.config.settings_path();
                        refused["cause"] = error.to_wire(&path.to_string_lossy());
                        refused
                    });
            }
            match answer["error"].as_str() {
                Some("authorization_pending") => {}
                Some("slow_down") => {
                    interval = answer["interval"].as_f64().unwrap_or(interval + 5.0);
                }
                Some("expired_token") => return Err(expired()),
                Some("access_denied") => {
                    return Err(sign_in_error(
                        host,
                        "denied",
                        "The sign-in was cancelled on GitHub.",
                    ));
                }
                error => {
                    return Err(sign_in_error(
                        host,
                        "failed",
                        answer["error_description"].as_str().map_or_else(
                            || {
                                format!(
                                    "GitHub refused the sign-in ({}).",
                                    error.unwrap_or("no reason given")
                                )
                            },
                            str::to_owned,
                        ),
                    ));
                }
            }
        }
    }

    /// Reads `path` as the app sign-in, whatever credential outranks it elsewhere; `None` when
    /// signed out.
    async fn read(
        &self,
        host: &str,
        operation: &str,
        path: &str,
    ) -> Result<Option<Value>, GitHubError> {
        let Some(token) = token(host).await? else {
            return Ok(None);
        };
        let (base, _) = super::api_urls(host);
        let request = Request {
            host,
            operation,
            method: reqwest::Method::GET,
            url: format!("{base}/{path}"),
            body: None,
            interactive: true,
            graphql: false,
            accept: None,
        };
        let held = Credential::new(host, token, Source::App);
        let answer = super::attempt(&held, &request).await?.settle()?;
        Ok(Some(answer.body))
    }

    async fn installations(&self, host: &str) -> Result<Option<Coverage>, GitHubError> {
        let mut installations = Vec::new();
        for page in 1..=MAX_PAGES {
            let path = format!("user/installations?per_page={PAGE_SIZE}&page={page}");
            let Some(listed) = self.read(host, "appInstallations", &path).await? else {
                return Ok(None);
            };
            let listed = items(&listed, "installations")?;
            let full = listed.len() >= PAGE_SIZE;
            installations.extend(listed);
            if !full {
                break;
            }
        }
        let mut coverage = Coverage {
            accounts: HashSet::new(),
            repositories: HashSet::new(),
        };
        for installation in installations {
            let Some(login) = installation["account"]["login"].as_str() else {
                continue;
            };
            let login = login.to_lowercase();
            if installation["repository_selection"] == "all" {
                coverage.accounts.insert(login);
                continue;
            }
            for page in 1.. {
                // Past the cap the list is cut short; the whole account counts as reached.
                if page > MAX_PAGES {
                    coverage.accounts.insert(login);
                    break;
                }
                let path = format!(
                    "user/installations/{}/repositories?per_page={PAGE_SIZE}&page={page}",
                    installation["id"]
                );
                let Some(listed) = self
                    .read(host, "appInstallationRepositories", &path)
                    .await?
                else {
                    return Ok(None);
                };
                let listed = items(&listed, "repositories")?;
                coverage.repositories.extend(
                    listed
                        .iter()
                        .filter_map(|repository| repository["full_name"].as_str())
                        .map(str::to_lowercase),
                );
                if listed.len() < PAGE_SIZE {
                    break;
                }
            }
        }
        Ok(Some(coverage))
    }

    async fn reach(&self, host: &str, repository: &str) -> Reach {
        let mut known = self.coverage.lock().await;
        if known
            .get(host)
            .is_none_or(|(expires, _)| Instant::now() >= *expires)
        {
            let read = self.installations(host).await.map_err(|_| ());
            let ttl = match read {
                Ok(_) => COVERAGE_TTL,
                Err(()) => COVERAGE_FAILURE_TTL,
            };
            known.insert(host.to_owned(), (Instant::now() + ttl, read));
        }
        let coverage = match &known[host].1 {
            Err(()) => return Reach::Unknown,
            Ok(None) => return Reach::SignedOut,
            Ok(Some(coverage)) => coverage,
        };
        let repository = owner_and_name(repository);
        let owner = repository.split('/').next().unwrap_or_default();
        if coverage.accounts.contains(owner) || coverage.repositories.contains(&repository) {
            Reach::Covered
        } else {
            Reach::NotCovered
        }
    }
}

fn items(answer: &Value, key: &str) -> Result<Vec<Value>, GitHubError> {
    answer[key].as_array().cloned().ok_or_else(|| {
        GitHubError::unreadable("appInstallations", &format!("Missing key at [\"{key}\"]"))
    })
}

/// Callers may name a repository as a URL, `host/owner/name` or `owner/name.git`.
fn owner_and_name(repository: &str) -> String {
    let lower = repository.trim().to_lowercase();
    let bare = lower.strip_suffix('/').unwrap_or(&lower);
    let segments: Vec<&str> = bare
        .strip_suffix(".git")
        .unwrap_or(&lower)
        .split(['/', ':'])
        .filter(|segment| !segment.is_empty())
        .collect();
    segments[segments.len().saturating_sub(2)..].join("/")
}

/// The signed-in access token for `host`, refreshed when due; none when not signed in.
pub(super) async fn token(host: &str) -> Result<Option<String>, GitHubError> {
    let host = normalized(host);
    match APP.get().filter(|_| host == HOST) {
        None => Ok(None),
        Some(app) => app.token(&host).await,
    }
}

/// Refreshes on the next `token` when `rejected` is the token GitHub just refused.
pub(super) fn invalidate(host: &str, rejected: &str) {
    if let Some(app) = APP.get()
        && app
            .session(&normalized(host))
            .is_some_and(|session| session.access_token == rejected)
    {
        app.refused
            .lock()
            .expect("refused")
            .insert(rejected.to_owned());
    }
}

/// `start`: the code the user enters on GitHub. The server finishes the sign-in on its own.
pub async fn begin(raw_host: &str) -> Result<Value, Value> {
    let host = normalized(raw_host);
    let Some(app) = APP.get() else {
        return Err(sign_in_error(
            &host,
            "unsupported",
            format!("This server is not set up to sign in with {NAME}."),
        ));
    };
    if host != HOST {
        return Err(sign_in_error(
            &host,
            "unsupported",
            format!("{NAME} only signs in to {HOST}. Use a token or the GitHub CLI for {host}."),
        ));
    }
    let code = app
        .post_form(&host, "/login/device/code", &[])
        .await
        .map_err(|cause| {
            let detail = "The server could not reach GitHub to start the sign-in.";
            let mut error = sign_in_error(&host, "failed", detail);
            error["cause"] = cause;
            error
        })?;
    let text = |key: &str| code[key].as_str();
    let (Some(device_code), Some(user_code), Some(verification_uri), Some(expires_in)) = (
        text("device_code"),
        text("user_code"),
        text("verification_uri"),
        code["expires_in"].as_f64(),
    ) else {
        return Err(sign_in_error(
            &host,
            "failed",
            text("error_description").map_or_else(
                || {
                    format!(
                        "GitHub would not start the sign-in ({}).",
                        text("error").unwrap_or("no reason given")
                    )
                },
                str::to_owned,
            ),
        ));
    };
    let expires_at = now_ms() + (expires_in * 1_000.0) as i64;
    let outcome = watch::Sender::new(None);
    let poll = {
        let (host, device_code) = (host.clone(), device_code.to_owned());
        let (outcome, interval) = (outcome.clone(), code["interval"].as_f64().unwrap_or(5.0));
        tokio::spawn(async move {
            let result = app.poll(&host, &device_code, expires_at, interval).await;
            if result.is_ok() {
                app.refused.lock().expect("refused").clear();
            }
            settle(&outcome, result);
        })
        .abort_handle()
    };
    let previous = app
        .pending
        .lock()
        .expect("pending")
        .insert(host.clone(), Pending { outcome, poll });
    if let Some(previous) = previous {
        previous.end(sign_in_error(
            &host,
            "failed",
            "A newer sign-in replaced this one.",
        ));
    }
    Ok(json!({
        "userCode": user_code,
        "verificationUri": verification_uri,
        "expiresAt": expires_at,
    }))
}

/// `wait`: the account once the latest sign-in has saved a session.
pub async fn wait(raw_host: &str) -> Result<Value, Value> {
    let host = normalized(raw_host);
    let pending = APP.get().and_then(|app| {
        let pending = app.pending.lock().expect("pending");
        Some((app, pending.get(&host)?.outcome.subscribe()))
    });
    let Some((app, mut outcome)) = pending else {
        return Err(sign_in_error(
            &host,
            "not-started",
            "No sign-in is in progress. Start again.",
        ));
    };
    let ended = outcome.wait_for(Option::is_some).await.map_or_else(
        |_| {
            Err(sign_in_error(
                &host,
                "cancelled",
                "The sign-in was cancelled.",
            ))
        },
        |outcome| outcome.clone().unwrap_or(Ok(())),
    );
    ended?;
    // A new sign-in can reach different installations than the cached answer.
    app.coverage.lock().await.remove(&host);
    let refused = GitHubError::Authentication {
        host: host.clone(),
        operation: "appViewer".into(),
    };
    let viewer = app.read(&host, "appViewer", "user").await;
    let error = match viewer.map(|user| user.and_then(|u| u["login"].as_str().map(str::to_owned))) {
        Ok(Some(login)) => return Ok(json!({"account": login})),
        Ok(None) => refused,
        Err(error) => error,
    };
    let mut failed = sign_in_error(
        &host,
        "failed",
        "Signed in, but GitHub would not say which account it belongs to.",
    );
    failed["cause"] = error.defect();
    Err(failed)
}

pub fn cancel(raw_host: &str) {
    let host = normalized(raw_host);
    if let Some(app) = APP.get()
        && let Some(pending) = app.pending.lock().expect("pending").get(&host)
    {
        pending.end(sign_in_error(
            &host,
            "cancelled",
            "The sign-in was cancelled.",
        ));
    }
}

/// Whether the app sign-in reaches `owner/name`. A check that fails answers `covered`, so a GitHub
/// hiccup does not nag the user.
pub async fn access(raw_host: &str, repository: &str) -> &'static str {
    let Some(app) = APP.get() else {
        return "signed-out";
    };
    match app.reach(&normalized(raw_host), repository).await {
        Reach::Covered | Reach::Unknown => "covered",
        Reach::NotCovered => "not-covered",
        Reach::SignedOut => "signed-out",
    }
}

/// The credential for work pinned to one repository: the app's only where an installation is
/// confirmed to cover it, the user's own otherwise when there is one.
pub async fn credential_for(
    settings: &Value,
    host: &str,
    repository: &str,
) -> Result<Credential, GitHubError> {
    let covered = match APP.get() {
        None => false,
        Some(app) => matches!(
            app.reach(&normalized(host), repository).await,
            Reach::Covered
        ),
    };
    if !covered && let Ok(personal) = super::personal_credential(settings, host).await {
        return Ok(personal);
    }
    super::credential(settings, host).await
}

#[cfg(test)]
mod tests {
    use super::owner_and_name;

    #[test]
    fn repositories_are_named_by_their_last_two_segments() {
        for name in [
            "Acme/Widgets",
            "acme/widgets.git",
            "github.com/acme/widgets",
            "https://github.com/acme/widgets.git/",
            "git@github.com:acme/widgets.git",
        ] {
            assert_eq!(owner_and_name(name), "acme/widgets");
        }
        assert_eq!(owner_and_name("widgets"), "widgets");
    }
}
