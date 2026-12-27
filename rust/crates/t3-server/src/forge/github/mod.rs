//! The GitHub forge (`packages/source-control-github/src/server`): credentials from a token saved
//! in settings, the GitHub app sign-in, `GH_TOKEN` or `gh auth token`; REST and GraphQL over HTTPS
//! with T3's headers; a host-wide pause after a rate limit; and the checkout's repository from its
//! git remotes.
//!
//! Gaps: secret-provider token references are not read, and quota reserves are not tracked.

pub mod aliased;
pub mod app;
pub mod documents;
pub mod events;
pub mod listing;
pub mod media;
pub mod pulls;
pub mod repository;

use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::sync::Semaphore;

use crate::vcs::process;

const DEFAULT_TIMEOUT: Duration = Duration::from_secs(30);
/// GitHub's secondary limits penalize concurrent bursts.
const CONCURRENCY: usize = 8;
const GH_CONCURRENCY: usize = 4;
const TOKEN_TTL: Duration = Duration::from_secs(5 * 60);
const MISSING_TTL: Duration = Duration::from_secs(30);

/// Where a credential came from (`GitHubCredentialSource`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Source {
    Settings,
    App,
    Env,
    Gh,
}

impl Source {
    pub fn as_str(self) -> &'static str {
        match self {
            Source::Settings => "settings",
            Source::App => "app",
            Source::Env => "env",
            Source::Gh => "gh",
        }
    }
}

#[derive(Clone)]
pub struct Credential {
    pub host: String,
    pub token: String,
    pub source: Source,
    pub account: Option<String>,
    pub fingerprint: String,
}

impl Credential {
    fn new(host: &str, token: String, source: Source) -> Credential {
        Credential {
            host: host.to_owned(),
            fingerprint: fingerprint(host, &token),
            token,
            source,
            account: None,
        }
    }
}

tokio::task_local! {
    /// `PinnedGitHubCredential`: the one credential every request of an operation uses.
    static PINNED: Credential;
}

/// Runs `work` with every GitHub request under `credential`, when there is one.
pub async fn pinned<T>(credential: Option<Credential>, work: impl Future<Output = T>) -> T {
    match credential {
        Some(credential) => PINNED.scope(credential, work).await,
        None => work.await,
    }
}

/// Every way a GitHub call fails (`GitHubApiError` and the credential errors).
#[derive(Debug, Clone)]
pub enum GitHubError {
    CliMissing {
        host: String,
    },
    NotSignedIn {
        host: String,
        account: Option<String>,
    },
    HostDisabled {
        host: String,
    },
    /// The app sign-in could not be refreshed (`GitHubAppSessionError`).
    AppSession {
        host: String,
        cause: Value,
    },
    CliTimeout {
        host: String,
    },
    CliFailed {
        host: String,
    },
    Request {
        host: String,
        operation: String,
        detail: String,
    },
    Authentication {
        host: String,
        operation: String,
    },
    RateLimit {
        host: String,
        operation: String,
        retry_at: Option<i64>,
    },
    Paused {
        host: String,
        retry_at: i64,
    },
    NotFound {
        host: String,
        operation: String,
        github_errors: Vec<String>,
        credential: Option<Source>,
        account: Option<String>,
        /// GitHub read the repository and missed something in it, so the credential is not why.
        repository_visible: bool,
    },
    Response {
        host: String,
        operation: String,
        status: u16,
        messages: Option<Vec<String>>,
    },
    /// An API-level refusal (`GitHubSubjectScopeError`, `GitHubPullRequestReadError`, ...).
    Other {
        tag: &'static str,
        message: String,
        /// The encoded cause T3 carries, such as a decode failure's `SchemaError`.
        cause: Option<Value>,
    },
}

impl GitHubError {
    /// `readError`: a GitHub answer that does not decode, with the schema's complaint.
    pub fn unreadable(operation: &str, schema_message: &str) -> GitHubError {
        GitHubError::Other {
            tag: "GitHubPullRequestReadError",
            message: format!("GitHub returned an unreadable {operation} response."),
            cause: Some(json!({
                "_id": "Cause",
                "reasons": [{"_tag": "Fail", "error": {"_tag": "SchemaError", "message": schema_message}}],
            })),
        }
    }
}

impl GitHubError {
    pub fn message(&self) -> String {
        match self {
            GitHubError::CliMissing { host } => format!(
                "No GitHub credential for {host}: set GH_TOKEN, or install the GitHub CLI and run `gh auth login`."
            ),
            GitHubError::NotSignedIn {
                host,
                account: None,
            } => {
                format!("No GitHub credential for {host}: run `gh auth login --hostname {host}`.")
            }
            GitHubError::NotSignedIn {
                host,
                account: Some(account),
            } => format!(
                "No GitHub credential for {account} on {host}: run `gh auth login --hostname {host}` for that account or pick another in Settings → Source control & issues."
            ),
            GitHubError::HostDisabled { host } => {
                format!("GitHub host {host} is turned off in Settings → Source control & issues.")
            }
            GitHubError::AppSession { host, .. } => format!(
                "Could not refresh the {} sign-in for {host}. Check the server's connection to GitHub, or sign in again in Settings → Source control & issues.",
                app::NAME
            ),
            GitHubError::CliTimeout { host } => format!(
                "The GitHub CLI did not hand over a credential for {host} within 10 seconds. The server may be overloaded; try again."
            ),
            GitHubError::CliFailed { host } => format!(
                "The GitHub CLI could not hand over a credential for {host}. Check `gh auth status` on the server."
            ),
            GitHubError::Request { host, .. } => format!("Could not reach GitHub at {host}."),
            GitHubError::Authentication { host, .. } => format!(
                "GitHub refused the credential for {host}. Run `gh auth login --hostname {host}` and retry."
            ),
            GitHubError::RateLimit { .. } => "GitHub API rate limit exceeded.".into(),
            // Node's `SourceControlRateLimitPausedError` names the provider kind, not the product.
            GitHubError::Paused { host, .. } => {
                format!("github requests to {host} are paused until the rate limit resets.")
            }
            GitHubError::NotFound { github_errors, .. } => {
                let said = if github_errors.is_empty() {
                    String::new()
                } else {
                    format!(" GitHub said: {}", github_errors.join("; "))
                };
                match self.access_hint() {
                    None => format!("GitHub could not find the requested resource.{said}"),
                    Some(hint) => format!(
                        "GitHub could not find the requested resource, or the credential cannot see it.{said} {hint} {ACCESS_HINT_STAKES}"
                    ),
                }
            }
            GitHubError::Response {
                status, messages, ..
            } => match messages {
                Some(messages) if !messages.is_empty() => {
                    format!("GitHub returned an error: {}", messages.join("; "))
                }
                _ => format!("GitHub returned HTTP {status}."),
            },
            GitHubError::Other { message, .. } => message.clone(),
        }
    }

    /// The error's `_tag`, as a defect encodes its `name`.
    pub fn tag(&self) -> &'static str {
        match self {
            GitHubError::CliMissing { .. } => "GitHubCliMissingError",
            GitHubError::NotSignedIn { .. } => "GitHubNotSignedInError",
            GitHubError::HostDisabled { .. } => "GitHubHostDisabledError",
            GitHubError::AppSession { .. } => "GitHubAppSessionError",
            GitHubError::CliTimeout { .. } => "GitHubCliTimeoutError",
            GitHubError::CliFailed { .. } => "GitHubCliFailedError",
            GitHubError::Request { .. } => "GitHubApiRequestError",
            GitHubError::Authentication { .. } => "GitHubApiAuthenticationError",
            GitHubError::RateLimit { .. } => "GitHubApiRateLimitError",
            GitHubError::Paused { .. } => "SourceControlRateLimitPausedError",
            GitHubError::NotFound { .. } => "GitHubApiNotFoundError",
            GitHubError::Response { .. } => "GitHubApiResponseError",
            GitHubError::Other { tag, .. } => tag,
        }
    }

    /// `Schema.Defect` encoding of this error as a cause.
    pub fn defect(&self) -> Value {
        let mut defect = json!({"name": self.tag(), "message": self.message()});
        if let GitHubError::Other {
            cause: Some(cause), ..
        } = self
        {
            defect["cause"] = cause.clone();
        }
        if let GitHubError::AppSession { cause, .. } = self {
            defect["cause"] = cause.clone();
        }
        defect
    }

    /// `GitHubApiNotFoundError.accessHint`: which credential was refused and where to change it.
    pub fn access_hint(&self) -> Option<String> {
        let GitHubError::NotFound {
            host,
            credential,
            account,
            repository_visible: false,
            ..
        } = self
        else {
            return None;
        };
        let settings = "Settings → Source control & issues";
        let as_account = account
            .as_ref()
            .map_or(String::new(), |a| format!(" (account {a})"));
        Some(match credential {
            Some(Source::Gh) => format!(
                "T3 Code used {} for {host}. If another account can see it, pick that account in {settings}.",
                account
                    .as_ref()
                    .map_or("the active gh account".to_owned(), |a| format!(
                        "the gh account {a}"
                    ))
            ),
            Some(Source::Settings) => format!(
                "T3 Code used the token saved in Settings for {host}{as_account}. If another account can see it, replace the token in {settings}."
            ),
            Some(Source::App) => format!(
                "T3 Code used its {} sign-in for {host}{as_account}, which reaches only repositories where the app is installed. Change how T3 Code signs in under {settings}.",
                app::NAME
            ),
            Some(Source::Env) => format!(
                "T3 Code used the server's environment token for {host}{as_account}, which outranks the account picked in {settings}. If another account can see it, change or unset that token."
            ),
            None => {
                format!("If another GitHub account can see it, pick that account in {settings}.")
            }
        })
    }

    pub fn retry_at(&self) -> Option<i64> {
        match self {
            GitHubError::RateLimit { retry_at, .. } => *retry_at,
            GitHubError::Paused { retry_at, .. } => Some(*retry_at),
            _ => None,
        }
    }

    /// `PullRequestProviderError.reason`.
    pub fn reason(&self) -> &'static str {
        match self {
            GitHubError::CliMissing { .. } => "missing-tool",
            GitHubError::NotSignedIn { .. }
            | GitHubError::HostDisabled { .. }
            | GitHubError::Authentication { .. } => "unauthenticated",
            GitHubError::RateLimit { .. } | GitHubError::Paused { .. } => "rate-limited",
            GitHubError::NotFound { .. } => "not-found",
            GitHubError::Response {
                status, messages, ..
            } if *status == 403
                && !messages
                    .as_ref()
                    .is_some_and(|m| m.iter().any(|m| names_limit(m))) =>
            {
                "forbidden"
            }
            _ => "failed",
        }
    }
}

/// Follows the access hint in errors an agent reads (`ACCESS_HINT_STAKES`).
pub const ACCESS_HINT_STAKES: &str = "Until then T3 Code's own features stay broken for this repository, even if gh in a shell works, so the user needs to know.";

/// `normalizeHost`: lower case, no scheme, path or trailing dot.
pub fn normalize_host(host: &str) -> String {
    let trimmed = host.trim().to_lowercase();
    let without_scheme = trimmed
        .strip_prefix("https://")
        .or_else(|| trimmed.strip_prefix("http://"))
        .unwrap_or(&trimmed);
    without_scheme
        .split('/')
        .next()
        .unwrap_or_default()
        .trim_end_matches('.')
        .to_owned()
}

/// `gitHubApiUrls`: `(rest, graphql)`.
pub fn api_urls(host: &str) -> (String, String) {
    let normalized = normalize_host(host);
    if normalized == "github.com" {
        return (
            "https://api.github.com".into(),
            "https://api.github.com/graphql".into(),
        );
    }
    if normalized.ends_with(".ghe.com") {
        return (
            format!("https://api.{normalized}"),
            format!("https://api.{normalized}/graphql"),
        );
    }
    (
        format!("https://{normalized}/api/v3"),
        format!("https://{normalized}/api/graphql"),
    )
}

/// The enterprise tokens go to `GH_HOST` alone, so a remote URL cannot name who receives them.
fn environment_token(host: &str) -> Option<String> {
    let names: &[&str] = if host == "github.com" || host.ends_with(".ghe.com") {
        &["GH_TOKEN", "GITHUB_TOKEN"]
    } else if std::env::var("GH_HOST").is_ok_and(|v| v.trim().to_lowercase() == host) {
        &["GH_ENTERPRISE_TOKEN", "GITHUB_ENTERPRISE_TOKEN"]
    } else {
        &[]
    };
    names
        .iter()
        .filter_map(|name| std::env::var(name).ok())
        .map(|value| value.trim().to_owned())
        .find(|value| !value.is_empty())
}

fn fingerprint(host: &str, token: &str) -> String {
    let digest = Sha256::digest(token.as_bytes());
    let hex: String = digest.iter().map(|b| format!("{b:02x}")).collect();
    format!("{host}:{hex}")
}

fn gh_permits() -> &'static Semaphore {
    static PERMITS: OnceLock<Semaphore> = OnceLock::new();
    PERMITS.get_or_init(|| Semaphore::new(GH_CONCURRENCY))
}

async fn run_gh(
    operation: &str,
    args: &[&str],
    env: &[(&str, &str)],
    timeout_ms: u64,
) -> Result<process::Output, process::VcsError> {
    let _permit = gh_permits().acquire().await.expect("never closed");
    let cwd = std::env::current_dir()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_else(|_| "/".into());
    process::run(process::Run {
        operation,
        command: "gh",
        args: args.iter().map(|a| (*a).to_owned()).collect(),
        cwd: &cwd,
        env: env
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect(),
        timeout_ms: Some(timeout_ms),
        ..process::Run::default()
    })
    .await
}

/// `gh auth token --hostname <host> [--user <account>]`.
async fn token_from_gh(host: &str, account: Option<&str>) -> Result<String, GitHubError> {
    let mut args = vec!["auth", "token", "--hostname", host];
    if let Some(account) = account {
        args.extend(["--user", account]);
    }
    let env = [
        ("GH_DEBUG", ""),
        ("GH_PROMPT_DISABLED", "1"),
        ("GH_ENTERPRISE_TOKEN", ""),
        ("GITHUB_ENTERPRISE_TOKEN", ""),
    ];
    let not_signed_in = || GitHubError::NotSignedIn {
        host: host.to_owned(),
        account: account.map(str::to_owned),
    };
    match run_gh("GitHubCredentials.get", &args, &env, 10_000).await {
        Ok(output) => {
            let token = output.stdout.trim().to_owned();
            if token.is_empty() {
                Err(not_signed_in())
            } else {
                Ok(token)
            }
        }
        Err(error) => Err(match error.tag() {
            "VcsProcessSpawnError" => GitHubError::CliMissing {
                host: host.to_owned(),
            },
            "VcsProcessExitError" => not_signed_in(),
            "VcsProcessTimeoutError" => GitHubError::CliTimeout {
                host: host.to_owned(),
            },
            _ => GitHubError::CliFailed {
                host: host.to_owned(),
            },
        }),
    }
}

/// `gh config get user --host <host>`: the active login, read without a request.
async fn active_account(host: &str) -> String {
    run_gh(
        "GitHubCredentials.activeAccount",
        &["config", "get", "user", "--host", host],
        &[("GH_DEBUG", ""), ("GH_PROMPT_DISABLED", "1")],
        3_000,
    )
    .await
    .map(|o| o.stdout.trim().to_owned())
    .unwrap_or_default()
}

fn is_login(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 39
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

async fn from_active(host: &str) -> Result<(String, Option<String>), GitHubError> {
    let login = active_account(host).await;
    if is_login(&login) {
        match token_from_gh(host, Some(&login)).await {
            Ok(token) => {
                let account = (login != token).then_some(login);
                return Ok((token, account));
            }
            Err(GitHubError::NotSignedIn { .. }) => {}
            Err(error) => return Err(error),
        }
    }
    token_from_gh(host, None).await.map(|token| (token, None))
}

type CachedCredential = (Instant, Result<Credential, GitHubError>);

fn credential_cache() -> &'static tokio::sync::Mutex<HashMap<String, CachedCredential>> {
    static CACHE: OnceLock<tokio::sync::Mutex<HashMap<String, CachedCredential>>> = OnceLock::new();
    CACHE.get_or_init(Default::default)
}

/// Settings (`sourceControlHosts.github`): a saved literal token and the chosen account.
fn host_settings(settings: &Value, host: &str) -> (Option<String>, Option<String>, bool) {
    let github = &settings["sourceControlHosts"]["github"];
    let token = github["tokens"][host]
        .as_str()
        .map(str::trim)
        .filter(|t| !t.is_empty())
        .map(str::to_owned);
    let choice = &github["hosts"][host];
    let account = choice["account"].as_str().map(str::to_owned);
    let enabled = choice["enabled"].as_bool() != Some(false);
    (token, account, enabled)
}

/// `isGitHubHost`: API URLs are built from the host, so only a bare hostname may name one.
pub fn is_host_name(host: &str) -> bool {
    static PATTERN: OnceLock<regex::Regex> = OnceLock::new();
    PATTERN
        .get_or_init(|| {
            let label = "[a-z0-9](?:[a-z0-9-]*[a-z0-9])?";
            regex::Regex::new(&format!(r"^{label}(?:\.{label})*(?::[0-9]{{1,5}})?$")).expect("host")
        })
        .is_match(host)
}

/// GitHub's `refineUnknownRemote`: whether this server signs in to `raw_host` or has it switched
/// off.
pub async fn knows_host(settings: &Value, raw_host: &str) -> bool {
    let (_, _, enabled) = host_settings(settings, &normalize_host(raw_host));
    !enabled || credential(settings, raw_host).await.is_ok()
}

/// `GitHubCredentials.saved`: the token saved in settings, or the account chosen for the host.
fn saved(settings: &Value, host: &str) -> Result<Result<Credential, Option<String>>, GitHubError> {
    let (token, account, enabled) = host_settings(settings, host);
    if !is_host_name(host) {
        return Err(GitHubError::NotSignedIn {
            host: host.to_owned(),
            account: None,
        });
    }
    if !enabled {
        return Err(GitHubError::HostDisabled {
            host: host.to_owned(),
        });
    }
    Ok(token
        .map(|token| Credential::new(host, token, Source::Settings))
        .ok_or(account))
}

/// The credential requests to `raw_host` use: the operation's own, a token saved in settings, the
/// app sign-in, else `GH_TOKEN` or `gh`.
pub async fn credential(settings: &Value, raw_host: &str) -> Result<Credential, GitHubError> {
    let host = normalize_host(raw_host);
    if let Ok(pinned) = PINNED.try_with(Clone::clone) {
        return if pinned.host == host {
            Ok(pinned)
        } else {
            Err(GitHubError::Authentication {
                host,
                operation: "credential".into(),
            })
        };
    }
    if let Ok(saved) = saved(settings, &host)? {
        return Ok(saved);
    }
    match app::token(&host).await {
        Ok(Some(token)) => Ok(Credential::new(&host, token, Source::App)),
        Ok(None) => personal_credential(settings, &host).await,
        // A session that cannot refresh right now steps aside for the user's own credential.
        Err(error) => personal_credential(settings, &host)
            .await
            .map_err(|_| error),
    }
}

/// `GitHubCredentials.get`: the user's own credential, whatever the app reaches.
async fn personal_credential(settings: &Value, raw_host: &str) -> Result<Credential, GitHubError> {
    let host = normalize_host(raw_host);
    let account = match saved(settings, &host)? {
        Ok(saved) => return Ok(saved),
        Err(account) => account,
    };
    let key = match &account {
        Some(account) => format!("{host}\u{0}{account}"),
        None => host.clone(),
    };
    let mut cache = credential_cache().lock().await;
    if let Some((expires, result)) = cache.get(&key)
        && Instant::now() < *expires
    {
        return result.clone();
    }
    let result = lookup(&host, account.as_deref()).await;
    let ttl = match &result {
        Ok(_) => Some(TOKEN_TTL),
        Err(GitHubError::CliFailed { .. }) => None,
        Err(_) => Some(MISSING_TTL),
    };
    if let Some(ttl) = ttl {
        cache.insert(key, (Instant::now() + ttl, result.clone()));
    }
    result
}

async fn lookup(host: &str, choice: Option<&str>) -> Result<Credential, GitHubError> {
    let (token, account, source) = if let Some(token) = environment_token(host) {
        (token, None, Source::Env)
    } else {
        let (token, account) = match choice {
            None => from_active(host).await?,
            Some(choice) => match token_from_gh(host, Some(choice)).await {
                Ok(token) => (token, Some(choice.to_owned())),
                Err(GitHubError::NotSignedIn { .. }) => from_active(host).await?,
                Err(error) => return Err(error),
            },
        };
        (token, account, Source::Gh)
    };
    Ok(Credential {
        account,
        ..Credential::new(host, token, source)
    })
}

pub async fn invalidate_credential(host: &str) {
    let host = normalize_host(host);
    credential_cache()
        .lock()
        .await
        .retain(|key, _| key.split('\u{0}').next() != Some(host.as_str()));
}

fn slots() -> &'static Semaphore {
    static SLOTS: OnceLock<Semaphore> = OnceLock::new();
    SLOTS.get_or_init(|| Semaphore::new(CONCURRENCY))
}

/// Host-wide pauses after a rate limit (`SourceControlRateLimit`), keyed by credential.
fn pauses() -> &'static Mutex<HashMap<String, i64>> {
    static PAUSES: OnceLock<Mutex<HashMap<String, i64>>> = OnceLock::new();
    PAUSES.get_or_init(Default::default)
}

/// The latest rate-limit reset any credential on `host` waits for.
pub fn paused_until(host: &str) -> Option<i64> {
    let prefix = format!("{}\u{0}", normalize_host(host));
    pauses()
        .lock()
        .expect("pauses")
        .iter()
        .filter(|(key, _)| key.starts_with(&prefix))
        .map(|(_, until)| *until)
        .max()
}

fn names_limit(text: &str) -> bool {
    let lower = text.to_lowercase();
    lower.contains("rate limit") || lower.contains("abuse detection mechanism")
}

fn retry_at_from(headers: &reqwest::header::HeaderMap, now: i64) -> Option<i64> {
    let header = |name: &str| headers.get(name).and_then(|v| v.to_str().ok());
    if let Some(value) = header("retry-after")
        && let Ok(seconds) = value.trim().parse::<f64>()
        && seconds.is_finite()
        && seconds >= 0.0
    {
        return Some(now + (seconds * 1000.0) as i64);
    }
    let reset = header("x-ratelimit-reset")?.parse::<f64>().ok()? * 1000.0;
    (reset.is_finite() && reset as i64 > now).then_some(reset as i64)
}

/// The client GitHub requests go through, and whether it rides gh's `http_unix_socket`
/// (`GitHubHttpClient`): gh sends plain HTTP over that socket, keeping the API authority.
async fn http_client() -> &'static (reqwest::Client, bool) {
    static CLIENT: tokio::sync::OnceCell<(reqwest::Client, bool)> =
        tokio::sync::OnceCell::const_new();
    CLIENT
        .get_or_init(|| async {
            let socket = run_gh(
                "GitHubHttpClient.config",
                &["config", "get", "http_unix_socket"],
                &[("GH_DEBUG", ""), ("GH_PROMPT_DISABLED", "1")],
                10_000,
            )
            .await
            .map(|output| output.stdout.trim().to_owned())
            .unwrap_or_default();
            let builder = crate::http_client::builder().timeout(DEFAULT_TIMEOUT);
            if socket.is_empty() {
                return (builder.build().expect("http client"), false);
            }
            let client = builder
                .unix_socket(std::path::PathBuf::from(socket))
                .build()
                .expect("http client");
            (client, true)
        })
        .await
}

/// A request URL as sent: `http:` when it rides gh's socket.
fn wire_url(url: &str, over_socket: bool) -> String {
    match url.strip_prefix("https://") {
        Some(rest) if over_socket => format!("http://{rest}"),
        _ => url.to_owned(),
    }
}

/// One GitHub request: `interactive` requests run through a host's pause (a user is waiting).
pub struct Request<'a> {
    pub host: &'a str,
    pub operation: &'a str,
    pub method: reqwest::Method,
    pub url: String,
    pub body: Option<Value>,
    pub interactive: bool,
    pub graphql: bool,
    /// Overrides the `accept` T3 sends by default (GraphQL's, or `application/vnd.github+json`).
    pub accept: Option<&'a str>,
}

pub struct Answer {
    pub status: u16,
    /// The body as sent, for answers that are not JSON (diffs, raw file contents).
    pub text: String,
    pub headers: reqwest::header::HeaderMap,
    pub body: Value,
    pub credential: Source,
    pub account: Option<String>,
}

/// How one send went; the last two are what the app sign-in may be missing an installation for.
enum Attempt {
    Answered(Answer),
    /// GitHub left part of the answer out for this credential.
    Withheld(Answer),
    Refused(GitHubError),
}

impl Attempt {
    fn settle(self) -> Result<Answer, GitHubError> {
        match self {
            Attempt::Answered(answer) | Attempt::Withheld(answer) => Ok(answer),
            Attempt::Refused(error) => Err(error),
        }
    }
}

/// `GitHubRequestPolicy.request`. The app reaches only repositories where it is installed, so what
/// GitHub refused it is asked once more with the user's own credential.
pub async fn send(settings: &Value, request: Request<'_>) -> Result<Answer, GitHubError> {
    let held = credential(settings, request.host).await?;
    let handed_on = held.source == Source::App && PINNED.try_with(|_| ()).is_err();
    let first = attempt(&held, &request).await?;
    if handed_on
        && !matches!(first, Attempt::Answered(_))
        && let Ok(personal) = personal_credential(settings, request.host).await
    {
        return attempt(&personal, &request).await?.settle();
    }
    first.settle()
}

/// Whether a GraphQL answer left something out for this credential. A pull request or issue missing
/// in a repository it read is missing for every credential.
fn withheld(errors: &[Value]) -> bool {
    let missing_in_repository = |error: &Value| {
        error["type"] == "NOT_FOUND"
            && error["path"].as_array().is_some_and(|path| {
                path.len() == 2
                    && path[0].as_str().is_some_and(|alias| {
                        alias == "repository"
                            || alias
                                .strip_prefix('_')
                                .and_then(|rest| rest.strip_suffix("_repository"))
                                .is_some_and(|index| {
                                    !index.is_empty() && index.bytes().all(|b| b.is_ascii_digit())
                                })
                    })
            })
    };
    !errors.iter().all(missing_in_repository)
        && errors
            .iter()
            .any(|error| error["type"] == "NOT_FOUND" || error["type"] == "FORBIDDEN")
}

async fn attempt(held: &Credential, request: &Request<'_>) -> Result<Attempt, GitHubError> {
    let host = held.host.clone();
    let pause_key = format!("{host}\u{0}{}", held.fingerprint);
    let now = crate::time::now_ms();
    if !request.interactive
        && let Some(&retry_at) = pauses().lock().expect("pauses").get(&pause_key)
        && retry_at > now
    {
        return Err(GitHubError::Paused { host, retry_at });
    }
    let _slot = slots().acquire().await.expect("never closed");
    let (client, over_socket) = http_client().await;
    let mut builder = client
        .request(request.method.clone(), wire_url(&request.url, *over_socket))
        .header("x-github-api-version", "2022-11-28")
        .header("user-agent", "t3code")
        .header("authorization", format!("Bearer {}", held.token))
        .header(
            "accept",
            request.accept.unwrap_or(if request.graphql {
                "application/graphql-response+json, application/json"
            } else {
                "application/vnd.github+json"
            }),
        );
    if let Some(body) = &request.body {
        builder = builder.json(body);
    }
    let operation = request.operation.to_owned();
    let response = builder.send().await.map_err(|error| GitHubError::Request {
        host: host.clone(),
        operation: operation.clone(),
        detail: error.to_string(),
    })?;
    let status = response.status().as_u16();
    let headers = response.headers().clone();
    let text = response
        .text()
        .await
        .map_err(|error| GitHubError::Request {
            host: host.clone(),
            operation: operation.clone(),
            detail: error.to_string(),
        })?;
    let body: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
    let graphql_errors: Option<Vec<Value>> = body["errors"].as_array().cloned();
    let remaining_zero = headers
        .get("x-ratelimit-remaining")
        .and_then(|v| v.to_str().ok())
        == Some("0");
    let error_messages = |errors: &[Value]| -> Vec<String> {
        errors
            .iter()
            .filter_map(|e| e["message"].as_str().map(str::to_owned))
            .collect()
    };
    let rate_limited = status == 429
        || (request.graphql
            && graphql_errors.as_ref().is_some_and(|errors| {
                remaining_zero
                    || errors.iter().any(|e| {
                        e["type"] == "RATE_LIMITED"
                            || e["message"].as_str().is_some_and(|m| {
                                let m = m.to_lowercase();
                                m.contains("rate limit exceeded")
                                    || m.contains("rate limit already exceeded")
                            })
                    })
            }))
        || (status == 403
            && (remaining_zero
                || names_limit(&text)
                || graphql_errors
                    .as_ref()
                    .is_some_and(|e| error_messages(e).iter().any(|m| names_limit(m)))));
    if rate_limited {
        let retry_at = retry_at_from(&headers, now);
        pauses()
            .lock()
            .expect("pauses")
            .insert(pause_key, retry_at.unwrap_or(now + 60_000));
        return Err(GitHubError::RateLimit {
            host,
            operation,
            retry_at,
        });
    }
    pauses().lock().expect("pauses").remove(&pause_key);
    if status == 401 {
        app::invalidate(&host, &held.token);
        invalidate_credential(&host).await;
        return Err(GitHubError::Authentication { host, operation });
    }
    if status == 404 {
        return Ok(Attempt::Refused(GitHubError::NotFound {
            host,
            operation,
            github_errors: Vec::new(),
            credential: Some(held.source),
            account: held.account.clone(),
            repository_visible: false,
        }));
    }
    if !(200..300).contains(&status) {
        let messages = match (&graphql_errors, request.graphql) {
            (_, false) => rest_error_messages(&body),
            (Some(errors), true) => Some(error_messages(errors)),
            (None, true) => None,
        };
        let not_installed = status == 403
            && messages.iter().flatten().any(|message| {
                message
                    .to_lowercase()
                    .contains("not accessible by integration")
            });
        let error = GitHubError::Response {
            host,
            operation,
            status,
            messages,
        };
        return if not_installed {
            Ok(Attempt::Refused(error))
        } else {
            Err(error)
        };
    }
    let answer = Answer {
        status,
        text,
        headers,
        body,
        credential: held.source,
        account: held.account.clone(),
    };
    Ok(match graphql_errors {
        Some(errors) if request.graphql && withheld(&errors) => Attempt::Withheld(answer),
        _ => Attempt::Answered(answer),
    })
}

/// `restErrorMessages`: the message, then each of `errors` (a string, its message, or
/// `field code`); `None` for a body that is not that shape.
fn rest_error_messages(body: &Value) -> Option<Vec<String>> {
    let object = body.as_object()?;
    let message = match object.get("message") {
        None => None,
        Some(Value::String(message)) => Some(message.clone()),
        Some(_) => return None,
    };
    let mut details = Vec::new();
    match object.get("errors") {
        None => {}
        Some(Value::Array(errors)) => {
            for error in errors {
                let field = |key: &str| match error.get(key) {
                    None => Ok(None),
                    Some(Value::String(s)) => Ok(Some(s.clone())),
                    Some(_) => Err(()),
                };
                match error {
                    Value::String(text) => details.push(text.clone()),
                    Value::Object(_) => {
                        let (Ok(message), Ok(field_name), Ok(code)) =
                            (field("message"), field("field"), field("code"))
                        else {
                            return None;
                        };
                        if let Some(message) = message {
                            details.push(message);
                        } else if let (Some(field_name), Some(code)) = (field_name, code) {
                            details.push(format!("{field_name} {code}"));
                        }
                    }
                    _ => return None,
                }
            }
        }
        Some(_) => return None,
    }
    let messages: Vec<String> = message.into_iter().chain(details).collect();
    (!messages.is_empty()).then_some(messages)
}

/// A GraphQL query: `data`, or the GraphQL errors as a response error.
pub async fn graphql(
    settings: &Value,
    host: &str,
    operation: &str,
    query: &str,
    variables: Value,
    interactive: bool,
) -> Result<Value, GitHubError> {
    graphql_tolerating(
        settings,
        host,
        operation,
        query,
        variables,
        interactive,
        |_| false,
    )
    .await
}

/// `graphql`, keeping an answer's data when every GraphQL error in it is one `tolerated` accepts
/// (`toleratingMissingPullRef`); the caller sees which errors came along.
pub async fn graphql_tolerating(
    settings: &Value,
    host: &str,
    operation: &str,
    query: &str,
    variables: Value,
    interactive: bool,
    tolerated: impl Fn(&[Value]) -> bool,
) -> Result<Value, GitHubError> {
    let (_, url) = api_urls(host);
    let answer = send(
        settings,
        Request {
            host,
            operation,
            method: reqwest::Method::POST,
            url,
            body: Some(json!({"query": query, "variables": variables})),
            interactive,
            graphql: true,
            accept: None,
        },
    )
    .await?;
    // The GraphQL client fails on any error in an answer, data or not.
    if let Some(errors) = answer.body["errors"].as_array().filter(|e| !e.is_empty())
        && !(answer.status == 200 && !answer.body["data"].is_null() && tolerated(errors))
    {
        return Err(graphql_failure(host, operation, &answer, errors));
    }
    Ok(answer.body["data"].clone())
}

/// How T3's GraphQL client fails an answer carrying `errors` (`fromClientError`).
pub(crate) fn graphql_failure(
    host: &str,
    operation: &str,
    answer: &Answer,
    errors: &[Value],
) -> GitHubError {
    let described = errors
        .iter()
        .map(|e| {
            let message = e["message"].as_str().unwrap_or_default();
            match e["path"].as_array().filter(|p| !p.is_empty()) {
                None => message.to_owned(),
                Some(path) => format!(
                    "{message} (at {})",
                    path.iter()
                        .map(|seg| match seg {
                            Value::String(s) => s.clone(),
                            other => other.to_string(),
                        })
                        .collect::<Vec<_>>()
                        .join(".")
                ),
            }
        })
        .collect::<Vec<_>>();
    let lookup_only = errors.iter().all(|e| {
        e["type"] == "NOT_FOUND"
            && match e["path"].as_array() {
                None => true,
                Some(path) => {
                    path.iter().skip(1).all(Value::is_number)
                        || (path.len() == 2
                            && path[0] == "repository"
                            && matches!(
                                path[1].as_str(),
                                Some("issue" | "pullRequest" | "issueOrPullRequest")
                            ))
                }
            }
    });
    if lookup_only {
        let repository_visible = errors.iter().all(|e| {
            e["path"]
                .as_array()
                .is_some_and(|p| p.len() > 1 && p[0] == "repository")
        });
        return GitHubError::NotFound {
            host: normalize_host(host),
            operation: operation.to_owned(),
            github_errors: described,
            credential: Some(answer.credential),
            account: answer.account.clone(),
            repository_visible,
        };
    }
    GitHubError::Response {
        host: normalize_host(host),
        operation: operation.to_owned(),
        status: answer.status,
        messages: Some(described),
    }
}

/// A REST read: the decoded body.
pub async fn rest_get(
    settings: &Value,
    host: &str,
    operation: &str,
    path: &str,
    interactive: bool,
) -> Result<Value, GitHubError> {
    let (base, _) = api_urls(host);
    send(
        settings,
        Request {
            host,
            operation,
            method: reqwest::Method::GET,
            url: format!("{base}/{path}"),
            body: None,
            interactive,
            graphql: false,
            accept: None,
        },
    )
    .await
    .map(|answer| answer.body)
}
