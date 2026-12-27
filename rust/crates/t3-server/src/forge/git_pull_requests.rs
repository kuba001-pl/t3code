//! `git.resolvePullRequest` and `git.preparePullRequestThread` (`GitManager.ts`), over the
//! checkout's source control provider.

use serde_json::{Value, json};

use crate::SharedState;
use crate::auth::Session;
use crate::forge::github::pulls::{self, ReadFailure};
use crate::forge::gitlab;
use crate::forge::kinds;
use crate::rpc::Reply;
use crate::vcs::driver;
use crate::workspace::wire::{fail, require, success};

const READ: &str = "orchestration:read";
const WRITE: &str = "source-control:write";
const OPERATE: &str = "orchestration:operate";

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

/// `SourceControlProviderError` as a host's provider reports a failed read.
pub fn provider_error(
    kind: &str,
    operation: &str,
    cwd: &str,
    reference: &str,
    failure: &ReadFailure,
) -> Value {
    let mut error = json!({
        "_tag": "SourceControlProviderError",
        "provider": kind,
        "operation": operation,
        "cwd": cwd,
        "reference": reference,
        "detail": failure.detail,
    });
    if let Some(command) = failure.command {
        error["command"] = json!(command);
    }
    if let Some(reason) = failure.reason {
        error["reason"] = json!(reason);
    }
    if let Some(cause) = &failure.cause {
        error["cause"] = cause.clone();
    }
    error
}

/// `unsupportedProvider`: a forge with no provider on this server. GitHub and GitLab are ported;
/// the other forges answer as a server whose feature flags leave them out.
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
            "name": "VcsUnsupportedOperationError",
            "message": format!("VCS operation is unsupported for unknown in VcsDriverRegistry.resolve: No supported VCS repository was detected at {cwd}."),
        },
    })
}

/// The host and project of a merge request's address.
pub fn merge_request_project(url: &str) -> Option<(String, String)> {
    let url = reqwest::Url::parse(url).ok()?;
    let (project, number) = url.path().split_once("/-/merge_requests/")?;
    let number = number.split('/').next().unwrap_or_default();
    if number.is_empty() || !number.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    let host = url.host_str()?;
    let host = url
        .port()
        .map_or(host.to_owned(), |port| format!("{host}:{port}"));
    let project = crate::host::assets::decode_uri_component(project)?;
    Some((host, project.trim_matches('/').to_owned()))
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
    if kind != "gitlab"
        && merge_request_project(reference).is_some_and(|(host, _)| host == "gitlab.com")
    {
        kind = "gitlab";
    }
    if kind == "gitlab" {
        return gitlab::merge_requests::read(cwd, reference)
            .await
            .map_err(|error| {
                provider_error(kind, "getChangeRequest", cwd, reference, &error.into())
            });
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
        .map_err(|failure| provider_error(kind, "getChangeRequest", cwd, reference, &failure))
}

pub async fn dispatch(
    state: &SharedState,
    session: &Session,
    tag: &str,
    payload: &Value,
) -> Option<Reply> {
    if tag == "git.preparePullRequestThread" {
        return Some(prepare_pull_request_thread(state, session, payload).await);
    }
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

async fn prepare_pull_request_thread(
    state: &SharedState,
    session: &Session,
    payload: &Value,
) -> Reply {
    let cwd = match crate::forge::non_blank_string(payload, "cwd") {
        Ok(cwd) => cwd,
        Err(reply) => return reply,
    };
    let reference = match crate::forge::non_blank_string(payload, "reference") {
        Ok(reference) => normalize_reference(reference),
        Err(reply) => return reply,
    };
    let worktree = match payload.get("mode") {
        Some(Value::String(mode)) if mode == "local" || mode == "worktree" => mode == "worktree",
        None => return crate::workspace::wire::die("Missing key\n  at [\"mode\"]".to_owned()),
        Some(other) => {
            return crate::workspace::wire::die(format!(
                "Expected \"local\" | \"worktree\", got {other}\n  at [\"mode\"]"
            ));
        }
    };
    let thread_id = payload.get("threadId").and_then(Value::as_str);
    let mut scopes = vec![WRITE];
    if worktree && thread_id.is_some() {
        scopes.push(OPERATE);
    }
    if let Some(denied) = require(session, &scopes) {
        return denied;
    }
    if !worktree
        && let Err(error) = crate::forge::pr_thread::assert_checkout_idle(
            state,
            "GitWorkflowService.preparePullRequestThread",
            cwd,
        )
        .await
    {
        return fail(error.to_wire());
    }
    if driver::repository_root(cwd).await.is_none() {
        return fail(unresolved_driver(
            "GitWorkflowService.preparePullRequestThread",
            cwd,
        ));
    }
    let input = crate::forge::pr_thread::Input {
        cwd,
        reference,
        worktree,
        thread_id,
    };
    match crate::forge::pr_thread::prepare(state, &input).await {
        Ok(result) => {
            crate::vcs::broadcaster::get().refresh_in_background(cwd);
            success(result)
        }
        Err(error) => fail(error),
    }
}
