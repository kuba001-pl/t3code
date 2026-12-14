//! `git.resolvePullRequest` and `git.preparePullRequestThread` (`GitManager.ts`), over the
//! checkout's source control provider.

use serde_json::{Value, json};

use crate::SharedState;
use crate::auth::Session;
use crate::forge::github::pulls::{self, ReadFailure};
use crate::forge::kinds;
use crate::rpc::Reply;
use crate::vcs::driver;
use crate::workspace::wire::{fail, require, success};

const READ: &str = "orchestration:read";

/// `normalizePullRequestReference`.
fn normalize_reference(reference: &str) -> String {
    let trimmed = reference.trim();
    match trimmed.strip_prefix('#') {
        Some(digits) if !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()) => {
            digits.to_owned()
        }
        _ => trimmed.to_owned(),
    }
}

/// `toResolvedPullRequest`.
pub fn resolved_pull_request(record: &Value) -> Value {
    json!({
        "number": record["number"],
        "title": record["title"],
        "url": record["url"],
        "baseBranch": record["baseRefName"],
        "headBranch": record["headRefName"],
        "state": record.get("state").cloned().unwrap_or(json!("open")),
    })
}

/// `SourceControlProviderError` as the GitHub provider reports a failed read.
pub fn provider_error(operation: &str, cwd: &str, reference: &str, failure: &ReadFailure) -> Value {
    let mut error = json!({
        "_tag": "SourceControlProviderError",
        "provider": "github",
        "operation": operation,
        "cwd": cwd,
        "reference": reference,
        "detail": failure.detail,
    });
    if let Some(reason) = failure.reason {
        error["reason"] = json!(reason);
    }
    if let Some(cause) = &failure.cause {
        error["cause"] = cause.clone();
    }
    error
}

/// `unsupportedProvider`: a forge with no provider on this server. Only GitHub is ported, so the
/// other forges answer as a server whose feature flags leave them out.
pub fn unsupported_provider(kind: &str, operation: &str, cwd: &str, reference: &str) -> Value {
    json!({
        "_tag": "SourceControlProviderError",
        "provider": kind,
        "operation": operation,
        "cwd": cwd,
        "reference": reference,
        "detail": format!("No {kind} source control provider is registered."),
    })
}

/// `contextHost`: the host (and port) of the provider a context names.
pub fn context_host(context: &kinds::ProviderContext) -> Option<String> {
    let url = reqwest::Url::parse(&context.provider.base_url).ok()?;
    url.host_str()
        .map(|h| url.port().map_or(h.to_owned(), |p| format!("{h}:{p}")))
}

/// The `GitManagerError` a workflow raises for a cwd that is no repository.
pub fn unresolved_driver(operation: &str, cwd: &str) -> Value {
    json!({
        "_tag": "GitManagerError",
        "operation": operation,
        "cwd": cwd,
        "detail": "Failed to resolve the VCS driver for this Git workflow.",
        "cause": {
            "message": format!("VCS operation is unsupported for unknown in VcsDriverRegistry.resolve: No supported VCS repository was detected at {cwd}."),
            "name": "VcsUnsupportedOperationError",
        },
    })
}

/// `SourceControlProvider.getChangeRequest` over the checkout's detected provider.
pub async fn get_change_request(
    settings: &Value,
    cwd: &str,
    reference: &str,
) -> Result<Value, Value> {
    let mut context = kinds::detect_provider_context(cwd).await;
    let mut kind = context.as_ref().map_or("unknown", |c| c.provider.kind);
    // `changeRequestProvider`: a URL on another forge's public host goes to that forge.
    if kind != "github"
        && let crate::forge::github::repository::Reference::Url(locator, _) =
            crate::forge::github::repository::parse_pull_request_reference(reference)
        && locator.host == "github.com"
    {
        kind = "github";
        context = None;
    }
    if kind != "github" {
        return Err(unsupported_provider(
            kind,
            "getChangeRequest",
            cwd,
            reference,
        ));
    }
    let host = context.as_ref().and_then(context_host);
    pulls::read_pull_request(settings, cwd, reference, host.as_deref())
        .await
        .map_err(|failure| provider_error("getChangeRequest", cwd, reference, &failure))
}

pub async fn dispatch(
    state: &SharedState,
    session: &Session,
    tag: &str,
    payload: &Value,
) -> Option<Reply> {
    if tag != "git.resolvePullRequest" {
        return None;
    }
    if let Some(denied) = require(session, &[READ]) {
        return Some(denied);
    }
    let cwd = match crate::forge::non_blank_string(payload, "cwd") {
        Ok(cwd) => cwd,
        Err(reply) => return Some(reply),
    };
    let reference = match crate::forge::non_blank_string(payload, "reference") {
        Ok(reference) => normalize_reference(reference),
        Err(reply) => return Some(reply),
    };
    if driver::repository_root(cwd).await.is_none() {
        return Some(fail(unresolved_driver(
            "GitWorkflowService.resolvePullRequest",
            cwd,
        )));
    }
    let settings = crate::forge::settings(state);
    Some(match get_change_request(&settings, cwd, &reference).await {
        Ok(record) => success(json!({"pullRequest": resolved_pull_request(&record)})),
        Err(error) => fail(error),
    })
}
