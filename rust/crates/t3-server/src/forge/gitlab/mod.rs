//! GitLab through its own CLI (`packages/source-control-gitlab/src/server`): `glab` holds the
//! sign-in, and every call runs in the checkout it is about.

pub mod merge_requests;
pub mod summary;

use std::sync::OnceLock;

use regex::Regex;
use serde_json::{Value, json};

use crate::forge::remote::parse_git_remote_host;
use crate::vcs::process::{self, VcsError};

const TIMEOUT_MS: u64 = 30_000;
/// The environment's token is the default host's login; another host uses its own.
const TOKEN_VARIABLES: [&str; 3] = ["GITLAB_TOKEN", "GITLAB_ACCESS_TOKEN", "OAUTH_TOKEN"];

/// `hostOf`.
pub fn host_of(value: &str) -> String {
    static SCHEME: OnceLock<Regex> = OnceLock::new();
    let lower = value.trim().to_lowercase();
    let stripped = SCHEME
        .get_or_init(|| Regex::new(r"^[a-z][a-z0-9+.-]*://").expect("valid"))
        .replace(&lower, "");
    stripped.split('/').next().unwrap_or_default().to_owned()
}

fn default_host() -> String {
    let named = std::env::var("GITLAB_HOST").unwrap_or_default();
    host_of(if named.trim().is_empty() {
        "gitlab.com"
    } else {
        named.trim()
    })
}

fn has_environment_token() -> bool {
    TOKEN_VARIABLES
        .iter()
        .any(|name| std::env::var(name).is_ok_and(|token| !token.trim().is_empty()))
}

/// `classifyGlabFailure`.
fn classify_failure(stderr: &str) -> Option<&'static str> {
    let normalized = stderr.to_lowercase();
    if normalized.contains("glab auth login") || normalized.contains("invalid_grant") {
        Some("authentication")
    } else if normalized.contains("not found") || normalized.contains("404") {
        Some("not-found")
    } else {
        None
    }
}

/// `GitLabCliError`.
#[derive(Debug, Clone)]
pub struct CliError {
    pub tag: &'static str,
    pub operation: &'static str,
    pub detail: String,
    /// The host answered that there is no such thing.
    pub is_not_found: bool,
    /// `Schema.Defect` encoding of the cause.
    pub cause: Box<Value>,
}

impl CliError {
    fn of(error: &VcsError) -> Self {
        let kind = error.fields["failureKind"].as_str();
        let (tag, detail) = match (error.tag(), kind) {
            ("VcsProcessSpawnError", _) => (
                "GitLabCliUnavailableError",
                "GitLab CLI (`glab`) is required but not available on PATH.",
            ),
            ("VcsProcessExitError", Some("authentication")) => (
                "GitLabCliAuthenticationError",
                "GitLab CLI is not authenticated. Run `glab auth login` and retry.",
            ),
            ("VcsProcessExitError", Some("rate-limited")) => {
                ("GitLabCliRateLimitError", "GitLab API rate limit exceeded.")
            }
            _ => ("GitLabCliCommandError", "GitLab CLI command failed."),
        };
        Self {
            tag,
            operation: "execute",
            detail: detail.to_owned(),
            is_not_found: error.tag() == "VcsProcessExitError" && kind == Some("not-found"),
            cause: Box::new(error.as_defect()),
        }
    }

    /// What `glab` printed does not have the shape asked for.
    fn unreadable(tag: &'static str, operation: &'static str, detail: &str, cause: &str) -> Self {
        Self {
            tag,
            operation,
            detail: detail.to_owned(),
            is_not_found: false,
            cause: Box::new(json!({"name": "SchemaError", "message": cause})),
        }
    }

    pub fn defect(&self) -> Value {
        json!({
            "name": self.tag,
            "message": format!("GitLab CLI failed in {}: {}", self.operation, self.detail),
            "cause": self.cause,
        })
    }
}

#[derive(Default)]
pub struct Call<'a> {
    pub cwd: &'a str,
    /// The host `glab` is pointed at.
    pub host: Option<&'a str>,
    /// A host the arguments name themselves.
    pub named_host: Option<&'a str>,
    pub args: Vec<String>,
    pub stdin: Option<String>,
    pub max_output_bytes: Option<usize>,
}

/// Without a named host `glab` picks one of the checkout's remotes, which may be another host's.
async fn has_other_host(cwd: &str) -> bool {
    let own = default_host();
    let own = own.split(':').next().unwrap_or_default();
    let run = process::Run::git("GitLabCli.remotes", cwd, &["remote", "-v"]).allow_non_zero();
    match process::run(run).await {
        Ok(output) => output.stdout.lines().any(|line| {
            line.split_whitespace()
                .nth(1)
                .and_then(parse_git_remote_host)
                .is_some_and(|remote| remote.hostname != own)
        }),
        Err(_) => true,
    }
}

/// `GitLabCli.execute`.
pub async fn execute(call: Call<'_>) -> Result<process::Output, CliError> {
    let named: Vec<&str> = [call.host, call.named_host].into_iter().flatten().collect();
    let withhold_token = if named.is_empty() {
        has_environment_token() && has_other_host(call.cwd).await
    } else {
        let own = default_host();
        named.iter().any(|host| host_of(host) != own)
    };
    let mut env = Vec::new();
    if let Some(host) = call.host {
        env.push(("GITLAB_HOST".to_owned(), host.to_owned()));
    }
    if withhold_token {
        env.extend(TOKEN_VARIABLES.map(|name| (name.to_owned(), String::new())));
    }
    process::run(process::Run {
        operation: "GitLabCli.execute",
        command: "glab",
        args: call.args,
        cwd: call.cwd,
        stdin: call.stdin,
        env,
        timeout_ms: Some(TIMEOUT_MS),
        max_output_bytes: call.max_output_bytes,
        not_found_detail: Some("Merge request not found.".into()),
        classify: Some(classify_failure),
        ..Default::default()
    })
    .await
    .map_err(|error| CliError::of(&error))
}

/// The JSON a call printed, or `None` when it is none.
fn parsed(output: &process::Output) -> Option<Value> {
    serde_json::from_str(output.stdout.trim()).ok()
}
