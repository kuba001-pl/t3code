//! `sourceControl.lookupRepository` (`SourceControlRepositoryService.lookupRepository` over
//! `GitHubSourceControlProvider.getRepositoryCloneUrls`).

use serde_json::{Value, json};

use super::github::{self, GitHubError, repository};
use crate::SharedState;
use crate::auth::Session;
use crate::rpc::Reply;
use crate::workspace::wire::{fail, require, success};

const READ: &str = "orchestration:read";
const WRITE: &str = "source-control:write";

pub(crate) fn repository_error(
    operation: &str,
    provider: &str,
    detail: &str,
    cause: Option<Value>,
) -> Value {
    let mut error = json!({
        "_tag": "SourceControlRepositoryError",
        "provider": provider,
        "operation": operation,
        "detail": detail,
    });
    if let Some(cause) = cause {
        error["cause"] = cause;
    }
    error
}

/// `transportSafeSourceControlErrorValue`: control characters as spaces, runs of space as one.
fn transport_safe(value: &str) -> String {
    value
        .chars()
        .map(|c| {
            if (c as u32) < 32 || c as u32 == 127 {
                ' '
            } else {
                c
            }
        })
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

/// The provider failure behind a lookup, as the repository error's cause.
fn provider_failure(detail: &str, cause: Value) -> Value {
    json!({
        "name": "SourceControlProviderError",
        "message": format!(
            "Source control provider github failed in getRepositoryCloneUrls: {detail}"
        ),
        "cause": cause,
    })
}

fn lookup_failure(detail: &str, inner: Option<Value>) -> Value {
    let mut lookup = json!({"name": "GitHubRepositoryLookupError", "message": ""});
    if let Some(inner) = inner {
        lookup["cause"] = inner;
    }
    repository_error(
        "lookupRepository",
        "github",
        detail,
        Some(provider_failure(detail, lookup)),
    )
}

/// A failure without fixed product text: its detail may be upstream response text, so the user
/// gets a generic message and the detail stays in the cause (`userFacingSourceControlDetail`).
fn unexplained_failure(error: &GitHubError) -> Value {
    let failure = github::pulls::from_github_error(
        error,
        "Repository not found. Check the owner and name and try again.",
    );
    repository_error(
        "lookupRepository",
        "github",
        super::repository::GENERIC_DETAIL,
        Some(provider_failure(
            &failure.detail,
            failure.cause.unwrap_or(Value::Null),
        )),
    )
}

async fn viewer_login(settings: &Value, host: &str) -> Result<String, GitHubError> {
    let user = github::rest_get(settings, host, "getViewerLogin", "user", true).await?;
    Ok(user["login"].as_str().unwrap_or_default().trim().to_owned())
}

async fn lookup_github(state: &SharedState, payload: &Value) -> Result<Value, Value> {
    let settings = crate::forge::settings(state);
    let requested = payload["repository"].as_str().unwrap_or_default();
    let cwd = payload["cwd"].as_str().map(str::to_owned);
    let fallback = match &cwd {
        Some(cwd) => repository::resolve_for_checkout(cwd, None)
            .await
            .map(|l| l.host)
            .ok(),
        None => None,
    }
    .or_else(|| std::env::var("GH_HOST").ok())
    .unwrap_or_else(|| "github.com".into())
    .to_lowercase();
    let trimmed = requested.trim();
    let bare = trimmed
        .strip_suffix(".git")
        .or_else(|| trimmed.strip_suffix(".GIT"))
        .unwrap_or(trimmed);
    let locator = match repository::parse_repository_selector(requested, &fallback) {
        Some(locator) => Some(locator),
        None if !bare.is_empty() && !bare.contains(['/', ' ', '\t', '\n']) => {
            let owner = viewer_login(&settings, &fallback)
                .await
                .map_err(|error| unexplained_failure(&error))?;
            Some(repository::Locator {
                host: fallback.clone(),
                owner,
                name: bare.to_owned(),
            })
        }
        None => None,
    };
    let Some(locator) = locator else {
        return Err(lookup_failure("Repositories are named owner/name.", None));
    };
    let path = format!(
        "repos/{}/{}",
        super::remote::encode_uri_component(&locator.owner),
        super::remote::encode_uri_component(&locator.name)
    );
    let raw = github::rest_get(&settings, &locator.host, "getRepository", &path, true)
        .await
        .map_err(|error| match &error {
            GitHubError::NotFound { .. } => {
                let detail = format!(
                    "Repository {} was not found. Check the owner and name and try again.",
                    transport_safe(&format!("{}/{}", locator.owner, locator.name))
                );
                lookup_failure(&detail, Some(error.defect()))
            }
            other => unexplained_failure(other),
        })?;
    match (
        raw["full_name"].as_str(),
        raw["html_url"].as_str(),
        raw["ssh_url"].as_str(),
    ) {
        (Some(name), Some(url), Some(ssh)) => Ok(json!({
            "provider": "github",
            "nameWithOwner": name,
            "url": url,
            "sshUrl": ssh,
        })),
        _ => Err(lookup_failure(
            "GitHub returned an invalid repository.",
            None,
        )),
    }
}

pub async fn dispatch(
    state: &SharedState,
    session: &Session,
    tag: &str,
    payload: &Value,
) -> Option<Reply> {
    let (scope, required): (&str, &[&str]) = match tag {
        "sourceControl.lookupRepository" => (READ, &[]),
        "sourceControl.cloneRepository" => (WRITE, &["destinationPath"]),
        "sourceControl.publishRepository" => (WRITE, &["cwd", "repository"]),
        "projectClone.start" => (WRITE, &["projectId", "title", "destinationPath"]),
        "projectClone.cancel" | "projectClone.retry" => (WRITE, &["projectId"]),
        "subscribeProjectClones" => (READ, &[]),
        _ => return None,
    };
    if let Some(denied) = require(session, &[scope]) {
        return Some(denied);
    }
    for key in required {
        if let Err(reply) = super::non_blank_string(payload, key) {
            return Some(reply);
        }
    }
    let project_id = payload["projectId"].as_str().unwrap_or_default();
    let result = match tag {
        "subscribeProjectClones" => return Some(Reply::Feed(super::project_clone::subscribe())),
        "projectClone.start" => super::project_clone::start(state, payload).await,
        "projectClone.cancel" => {
            Ok(json!({"applied": super::project_clone::cancel(project_id).await}))
        }
        "projectClone.retry" => super::project_clone::retry(state, project_id)
            .await
            .map(|applied| json!({"applied": applied})),
        "sourceControl.cloneRepository" => {
            super::repository::clone_repository(state, payload, &Default::default()).await
        }
        "sourceControl.publishRepository" => {
            let published = super::repository::publish_repository(state, payload).await;
            // A failed push still leaves the new remote added.
            super::identity::resolve_fresh(payload["cwd"].as_str().unwrap_or_default().trim())
                .await;
            published
        }
        _ => lookup(state, payload).await,
    };
    Some(match result {
        Ok(value) => success(value),
        Err(error) => fail(error),
    })
}

/// The provider's own error behind a repository operation at GitLab.
pub fn gitlab_failure(operation: &str, error: &super::gitlab::CliError) -> Value {
    json!({
        "name": "SourceControlProviderError",
        "message": format!("Source control provider gitlab failed in {operation}: {}", error.detail),
        "cause": error.defect(),
    })
}

/// `SourceControlRepositoryService.lookupRepository`.
pub async fn lookup(state: &SharedState, payload: &Value) -> Result<Value, Value> {
    let provider = payload["provider"].as_str().unwrap_or("unknown");
    match provider {
        "unknown" => Err(repository_error(
            "lookupRepository",
            provider,
            "Choose a source control provider before continuing.",
            None,
        )),
        "github" => lookup_github(state, payload).await,
        "gitlab" => {
            let requested = payload["repository"].as_str().unwrap_or_default();
            let own = std::env::current_dir().unwrap_or_default();
            let own = own.to_string_lossy();
            let cwd = payload["cwd"].as_str().unwrap_or(&own);
            super::gitlab::merge_requests::repository_clone_urls(cwd, requested)
                .await
                .map(|mut found| {
                    found["provider"] = json!(provider);
                    found
                })
                .map_err(|error| {
                    let detail = if error.is_not_found {
                        format!(
                            "Repository {} was not found. Check the owner and name and try again.",
                            transport_safe(requested)
                        )
                    } else {
                        super::repository::GENERIC_DETAIL.to_owned()
                    };
                    let cause = gitlab_failure("getRepositoryCloneUrls", &error);
                    repository_error("lookupRepository", provider, &detail, Some(cause))
                })
        }
        // Other hosts' lookups run through their CLIs or APIs, which are not ported.
        other => Err(repository_error(
            "lookupRepository",
            other,
            "The source control operation could not be completed.",
            None,
        )),
    }
}
