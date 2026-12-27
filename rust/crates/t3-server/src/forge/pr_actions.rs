//! `PullRequestService.runAction` over GitHub (`runActionAndInvalidate`,
//! `GitHubPullRequestApi.runPullRequestAction`): the service's refusals and permission read,
//! then the mutation the action names; the reply is the pull request's summary when asked.

use serde_json::{Map, Value, json};

use super::github::documents as docs;
use super::github::listing::{self, trimmed};
use super::github::{self, GitHubError};
use super::merge_message::remove_agent_credits;
use super::pr_details::{
    github_project, operation_error, owner_name, read_viewer_access, viewer_permissions,
};
use super::pr_reads::{Ref, github_failure};
use super::pr_writes::{node_id, pinned_head};
use super::pull_requests::ListProject;
use crate::SharedState;
use crate::orchestration::settle_lookup::Merge;
use crate::orchestration::workspace::project_setting;

const ACTIONS: [&str; 11] = [
    "merge",
    "ready",
    "draft",
    "close",
    "reopen",
    "delete-branch",
    "update-branch",
    "enable-auto-merge",
    "disable-auto-merge",
    "revert",
    "approve-workflows",
];

fn positive_int(value: &Value, expected: &str, path: &str) -> Result<(), String> {
    match value.as_f64() {
        None => Err(format!("Expected {expected}\n  at {path}")),
        Some(n) if n.fract() != 0.0 => Err(format!("Expected an integer\n  at {path}")),
        Some(n) if n < 1.0 => Err(format!(
            "Expected a value greater than or equal to 1\n  at {path}"
        )),
        Some(_) => Ok(()),
    }
}

/// `PullRequestActionInput`'s fields before the reference.
pub fn check_stack(payload: &Value) -> Result<(), String> {
    if !payload["stackNumber"].is_null() {
        positive_int(
            &payload["stackNumber"],
            "number | null",
            "[\"stackNumber\"]",
        )?;
    }
    let heads = match &payload["expectedStackHeads"] {
        Value::Null => return Ok(()),
        Value::Array(heads) => heads,
        _ => return Err("Expected array | null\n  at [\"expectedStackHeads\"]".to_owned()),
    };
    for (index, head) in heads.iter().enumerate() {
        let at = |key: &str| format!("[\"expectedStackHeads\"][{index}][\"{key}\"]");
        if !head.is_object() {
            return Err(format!(
                "Expected object\n  at [\"expectedStackHeads\"][{index}]"
            ));
        }
        for key in ["number", "headSha"] {
            if head.get(key).is_none() {
                return Err(format!("Missing key\n  at {}", at(key)));
            }
            if key == "number" {
                positive_int(&head[key], "number", &at(key))?;
            }
        }
        match head["headSha"].as_str() {
            None => return Err(format!("Expected string\n  at {}", at("headSha"))),
            Some(sha) if sha.trim().is_empty() => {
                return Err(format!(
                    "Expected a non-blank string\n  at {}",
                    at("headSha")
                ));
            }
            Some(_) => {}
        }
    }
    Ok(())
}

/// `PullRequestActionInput`'s fields after the reference.
pub fn check_action(payload: &Value) -> Result<(), String> {
    let literal = |key: &str, allowed: &[&str]| {
        if payload[key].as_str().is_some_and(|v| allowed.contains(&v)) {
            return Ok(());
        }
        let allowed: Vec<String> = allowed.iter().map(|a| format!("\"{a}\"")).collect();
        Err(format!(
            "Expected {}\n  at [\"{key}\"]",
            allowed.join(" | ")
        ))
    };
    if payload.get("action").is_none() {
        return Err("Missing key\n  at [\"action\"]".to_owned());
    }
    literal("action", &ACTIONS)?;
    if !payload["mergeMethod"].is_null() {
        literal(
            "mergeMethod",
            &["merge", "squash", "rebase", "fast-forward"],
        )?;
    }
    if !payload["updateMethod"].is_null() {
        literal("updateMethod", &["merge", "rebase"])?;
    }
    match &payload["replyWithSummary"] {
        Value::Null | Value::Bool(true) => Ok(()),
        _ => Err("Expected true | null\n  at [\"replyWithSummary\"]".to_owned()),
    }
}

fn access_refusal(action: &str) -> &'static str {
    match action {
        "merge" => "You need write access on this repository to merge.",
        "ready" => {
            "You need write access on this repository, or to have opened this change request, to mark it ready for review."
        }
        "draft" => {
            "You need write access on this repository, or to have opened this change request, to return it to a draft."
        }
        "close" => {
            "You need write access on this repository, or to have opened this change request, to close it."
        }
        "update-branch" => {
            "You need write access on this repository, or to have opened this change request, to update its branch."
        }
        "reopen" => {
            "You need write access on this repository, or to have opened this change request, to reopen it."
        }
        "enable-auto-merge" => {
            "Auto-merge needs write access on this repository, and the repository has to allow it."
        }
        "disable-auto-merge" => {
            "You need write access on this repository to stop it being merged for you once it is ready."
        }
        "revert" => "You need write access on this repository to open a revert pull request.",
        "delete-branch" => "You need write access on the source repository to delete its branch.",
        _ => {
            "You need write access on this repository to approve workflows from a fork pull request."
        }
    }
}

fn not_found(host: &str, operation: &str) -> GitHubError {
    GitHubError::NotFound {
        host: github::normalize_host(host),
        operation: operation.to_owned(),
        github_errors: Vec::new(),
        credential: None,
        account: None,
        repository_visible: false,
    }
}

fn refused(number: u64, reason: &str) -> GitHubError {
    let message = match reason {
        "open-pr" => {
            format!("Close or merge pull request #{number} before deleting its source branch.")
        }
        "source-unavailable" => {
            format!("GitHub did not report a complete source branch for pull request #{number}.")
        }
        "unsafe-branch" => {
            "The source branch is a default or base branch and cannot be deleted here.".to_owned()
        }
        _ => "The source branch has new commits and was not deleted.".to_owned(),
    };
    GitHubError::Other {
        tag: "GitHubBranchDeletionRefusedError",
        message,
        cause: None,
    }
}

pub(super) fn merge_method(method: Option<&str>) -> &'static str {
    match method {
        Some("squash") => "SQUASH",
        Some("rebase") => "REBASE",
        _ => "MERGE",
    }
}

/// `toPullRequestActionSummary` of the pull request a mutation answered with.
pub(super) fn action_summary(raw: &Value) -> Option<Value> {
    if !raw.is_object() {
        return None;
    }
    let mut out = Map::new();
    out.insert("number".into(), raw["number"].clone());
    out.insert("title".into(), raw["title"].clone());
    out.insert("url".into(), raw["url"].clone());
    out.insert("headBranch".into(), raw["headRefName"].clone());
    out.insert("baseBranch".into(), raw["baseRefName"].clone());
    out.insert("state".into(), json!(listing::to_state(raw)));
    out.insert("isDraft".into(), raw["isDraft"].clone());
    out.insert("updatedAt".into(), raw["updatedAt"].clone());
    out.insert("mergedAt".into(), json!(trimmed(&raw["mergedAt"])));
    out.insert("closedAt".into(), json!(trimmed(&raw["closedAt"])));
    out.insert("author".into(), super::pr_details::actor(&raw["author"]));
    out.insert("headSha".into(), raw["headRefOid"].clone());
    super::pr_detail::auto_merge_fields(raw, &mut out);
    Some(Value::Object(out))
}

/// `toSummary(project, summary, observedAt, reply)`.
fn to_summary(project: &ListProject, raw: &Value, observed_at: i64) -> Value {
    let mut out = json!({
        "provider": "github",
        "projectId": project.project_id,
        "repository": project.repository,
        "number": raw["number"],
        "title": raw["title"],
        "url": raw["url"],
        "state": raw["state"],
        "headBranch": raw["headBranch"],
        "baseBranch": raw["baseBranch"],
        "closedAt": raw["closedAt"],
        "mergedAt": raw["mergedAt"],
        "updatedAt": raw["updatedAt"],
        "observedAt": observed_at,
        "isDraft": raw["isDraft"],
        "author": raw["author"],
    });
    if let Some(head) = raw["headSha"]
        .as_str()
        .map(str::trim)
        .filter(|h| !h.is_empty())
    {
        out["headSha"] = json!(head);
    }
    for key in ["autoMergeEnabled", "autoMergeMethod", "mergeQueue"] {
        if !raw[key].is_null() {
            out[key] = raw[key].clone();
        }
    }
    out
}

async fn graphql(
    settings: &Value,
    project: &ListProject,
    operation: &str,
    document: &str,
    variables: Value,
) -> Result<Value, GitHubError> {
    github::graphql(
        settings,
        &project.host,
        operation,
        document,
        variables,
        true,
    )
    .await
}

/// The mutation an action names; `Some` carries the pull request it answered with.
async fn run(
    settings: &Value,
    project: &ListProject,
    number: u64,
    payload: &Value,
    expected_head: Option<&str>,
    remove_credits: bool,
) -> Result<Option<Value>, GitHubError> {
    let action = payload["action"].as_str().unwrap_or_default();
    let (owner, name) = owner_name(&project.repository);
    let op = "runPullRequestAction";
    match action {
        "delete-branch" => {
            let op = "deletePullRequestBranch";
            let data = graphql(
                settings,
                project,
                op,
                docs::PULL_REQUEST_BRANCH_TO_DELETE,
                json!({"owner": owner, "name": name, "number": number}),
            )
            .await?;
            let branch = &data["repository"]["pullRequest"];
            if !branch.is_object() {
                return Err(not_found(&project.host, op));
            }
            if branch["state"] == "OPEN" {
                return Err(refused(number, "open-pr"));
            }
            let (Some(repository_id), Some(head), Some(head_oid)) = (
                trimmed(&branch["headRepository"]["id"]),
                trimmed(&branch["headRefName"]),
                trimmed(&branch["headRefOid"]),
            ) else {
                return Err(refused(number, "source-unavailable"));
            };
            if branch["baseRefName"].as_str() == Some(head.as_str()) {
                return Err(refused(number, "unsafe-branch"));
            }
            let reference = format!("refs/heads/{head}");
            let source = graphql(
                settings,
                project,
                op,
                docs::PULL_REQUEST_SOURCE_BRANCH,
                json!({"repositoryId": repository_id, "ref": reference}),
            )
            .await?;
            let repository = &source["node"];
            if repository["__typename"] != "Repository" {
                return Err(refused(number, "source-unavailable"));
            }
            if repository["ref"].is_null() {
                return Ok(None);
            }
            if repository["defaultBranchRef"].is_null()
                || repository["defaultBranchRef"]["name"].as_str() == Some(head.as_str())
            {
                return Err(refused(number, "unsafe-branch"));
            }
            if repository["ref"]["target"]["oid"].as_str() != Some(head_oid.as_str()) {
                return Err(refused(number, "head-changed"));
            }
            graphql(settings, project, op, docs::DELETE_PULL_REQUEST_BRANCH, json!({"input": {
                "repositoryId": repository_id,
                "refUpdates": [{"name": reference, "beforeOid": head_oid, "afterOid": "0000000000000000000000000000000000000000"}],
            }}))
            .await?;
            Ok(None)
        }
        "revert" => {
            let op = "revertPullRequest";
            let id = node_id(settings, project, number, op).await?;
            graphql(
                settings,
                project,
                op,
                docs::REVERT_PULL_REQUEST,
                json!({"pullRequestId": id}),
            )
            .await?;
            Ok(None)
        }
        "ready" | "draft" | "close" | "reopen" => {
            let (document, field) = match action {
                "ready" => (
                    docs::MARK_PULL_REQUEST_READY_FOR_REVIEW,
                    "markPullRequestReadyForReview",
                ),
                "draft" => (
                    docs::CONVERT_PULL_REQUEST_TO_DRAFT,
                    "convertPullRequestToDraft",
                ),
                "close" => (docs::CLOSE_PULL_REQUEST, "closePullRequest"),
                _ => (docs::REOPEN_PULL_REQUEST, "reopenPullRequest"),
            };
            let id = node_id(settings, project, number, op).await?;
            let data = graphql(
                settings,
                project,
                op,
                document,
                json!({"pullRequestId": id}),
            )
            .await?;
            Ok(action_summary(&data[field]["pullRequest"]))
        }
        _ => {
            let data = github::graphql_tolerating(
                settings,
                &project.host,
                op,
                docs::PULL_REQUEST_ACTION_STATE,
                json!({"owner": owner, "name": name, "number": number, "headRef": format!("refs/pull/{number}/head")}),
                true,
                |errors| errors.iter().all(super::pr_detail::is_missing_pull_ref),
            )
            .await?;
            let repository = &data["repository"];
            let state = &repository["pullRequest"];
            if !repository.is_object() || !state.is_object() {
                return Err(not_found(&project.host, op));
            }
            let id = state["id"].clone();
            if action == "disable-auto-merge" {
                return Ok(if state["isInMergeQueue"] == json!(true) {
                    let data = graphql(
                        settings,
                        project,
                        op,
                        docs::DEQUEUE_PULL_REQUEST,
                        json!({"pullRequestId": id}),
                    )
                    .await?;
                    action_summary(&data["dequeuePullRequest"]["mergeQueueEntry"]["pullRequest"])
                } else {
                    let data = graphql(
                        settings,
                        project,
                        op,
                        docs::DISABLE_PULL_REQUEST_AUTO_MERGE,
                        json!({"pullRequestId": id}),
                    )
                    .await?;
                    action_summary(&data["disablePullRequestAutoMerge"]["pullRequest"])
                });
            }
            if action == "update-branch" {
                if state["baseRef"]["compare"]["behindBy"] == json!(0) {
                    return Ok(None);
                }
                let method = if payload["updateMethod"] == "rebase" {
                    "REBASE"
                } else {
                    "MERGE"
                };
                let data = graphql(
                    settings,
                    project,
                    op,
                    docs::UPDATE_PULL_REQUEST_BRANCH,
                    json!({
                        "pullRequestId": id,
                        "expectedHeadOid": state["headRefOid"],
                        "updateMethod": method,
                    }),
                )
                .await?;
                return Ok(action_summary(
                    &data["updatePullRequestBranch"]["pullRequest"],
                ));
            }
            let ready = state["mergeStateStatus"]
                .as_str()
                .is_some_and(|s| matches!(s, "CLEAN" | "HAS_HOOKS" | "UNSTABLE"));
            let queue = state["isMergeQueueEnabled"] == json!(true);
            if queue && (ready || repository["autoMergeAllowed"] != json!(true)) {
                let expected = expected_head
                    .map(Value::from)
                    .unwrap_or_else(|| state["headRefOid"].clone());
                let data = graphql(
                    settings,
                    project,
                    op,
                    docs::ENQUEUE_PULL_REQUEST,
                    json!({"input": {
                        "pullRequestId": id,
                        "expectedHeadOid": expected,
                    }}),
                )
                .await?;
                return Ok(action_summary(
                    &data["enqueuePullRequest"]["mergeQueueEntry"]["pullRequest"],
                ));
            }
            let auto = queue || (action == "enable-auto-merge" && !ready);
            let mut merge = json!({
                "pullRequestId": id,
                "mergeMethod": merge_method(payload["mergeMethod"].as_str()),
            });
            if let Some(head) = expected_head {
                merge["expectedHeadOid"] = json!(head);
            }
            if remove_credits
                && !queue
                && payload["mergeMethod"] != "rebase"
                && let Some((body, head)) =
                    cleaned_message(settings, project, number, payload).await?
            {
                merge["commitBody"] = json!(body);
                if expected_head.is_none() {
                    merge["expectedHeadOid"] = head;
                }
            }
            Ok(if auto {
                let data = graphql(
                    settings,
                    project,
                    op,
                    docs::ENABLE_PULL_REQUEST_AUTO_MERGE,
                    json!({"input": merge}),
                )
                .await?;
                action_summary(&data["enablePullRequestAutoMerge"]["pullRequest"])
            } else {
                let data = graphql(
                    settings,
                    project,
                    op,
                    docs::MERGE_PULL_REQUEST,
                    json!({"input": merge}),
                )
                .await?;
                action_summary(&data["mergePullRequest"]["pullRequest"])
            })
        }
    }
}

/// GitHub's own merge message without its agent credits, and the head it was written for; `None`
/// when there is nothing to remove, or a merge queue will write the message itself.
async fn cleaned_message(
    settings: &Value,
    project: &ListProject,
    number: u64,
    payload: &Value,
) -> Result<Option<(String, Value)>, GitHubError> {
    let (owner, name) = owner_name(&project.repository);
    let op = "runPullRequestAction";
    let method = if payload["mergeMethod"] == "squash" {
        "SQUASH"
    } else {
        "MERGE"
    };
    let data = graphql(
        settings,
        project,
        op,
        docs::PULL_REQUEST_MERGE_MESSAGE,
        json!({"owner": owner, "name": name, "number": number, "method": method}),
    )
    .await?;
    let message = &data["repository"]["pullRequest"];
    if !message.is_object() {
        return Err(not_found(&project.host, op));
    }
    if message["isMergeQueueEnabled"] == json!(true) {
        return Ok(None);
    }
    let text = message["viewerMergeBodyText"].as_str().unwrap_or_default();
    let cleaned = remove_agent_credits(text);
    Ok((cleaned != text).then(|| (cleaned, message["headRefOid"].clone())))
}

/// `runAction`: a branch is deleted only by the verified account that reaches its repository.
async fn run_action(
    state: &SharedState,
    project: &ListProject,
    reference: &Ref,
    payload: &Value,
) -> Result<Option<Value>, Value> {
    check_supported(payload)?;
    let account = if payload["action"] == "delete-branch" {
        let settings = crate::forge::settings(state);
        let verified = super::pr_reads::verified_credential(
            &settings,
            &project.host,
            Some(&project.repository),
        )
        .await
        .map_err(|error| github_failure("runAction", "routeIdentity", &error))?;
        Some(verified.credential)
    } else {
        None
    };
    github::pinned(account, perform(state, project, reference, payload)).await
}

/// `runAction`'s refusals that need no read.
fn check_supported(payload: &Value) -> Result<(), Value> {
    let operation = "runAction";
    let action = payload["action"].as_str().unwrap_or_default();
    let stack = !payload["stackNumber"].is_null();
    if stack {
        let auto = matches!(action, "enable-auto-merge" | "disable-auto-merge");
        if !(matches!(action, "merge" | "update-branch") || auto)
            || (payload["expectedStackHeads"].is_null() && action != "disable-auto-merge")
            || (action == "update-branch" && payload["updateMethod"] != "rebase")
        {
            return Err(operation_error(
                operation,
                "This stack action is not supported or has no expected head revision.",
            ));
        }
    }
    if !ACTIONS.contains(&action) {
        return Err(operation_error(
            operation,
            &format!("This host cannot {action} a change request."),
        ));
    }
    if payload["mergeMethod"] == "fast-forward" {
        return Err(operation_error(
            operation,
            "This host cannot merge with the fast-forward strategy.",
        ));
    }
    Ok(())
}

/// The action itself; a summary when it answered with one.
async fn perform(
    state: &SharedState,
    project: &ListProject,
    reference: &Ref,
    payload: &Value,
) -> Result<Option<Value>, Value> {
    let operation = "runAction";
    let action = payload["action"].as_str().unwrap_or_default();
    let stack = !payload["stackNumber"].is_null();
    let settings = crate::forge::settings(state);
    let number = reference.number;
    let viewer = if action == "update-branch" {
        match super::pr_detail::viewer_permissions_with_branch(&settings, project, number).await {
            Ok(viewer) => Ok(viewer),
            Err(error)
                if !matches!(
                    error.tag(),
                    "GitHubApiRateLimitError" | "SourceControlRateLimitPausedError"
                ) =>
            {
                read_viewer_access(&settings, project, number)
                    .await
                    .map(|a| viewer_permissions(&a))
            }
            Err(error) => Err(error),
        }
    } else {
        read_viewer_access(&settings, project, number)
            .await
            .map(|a| viewer_permissions(&a))
    }
    .map_err(|e| github_failure(operation, "getViewerPermissions", &e))?;
    let stack_rebase = stack && action == "update-branch";
    let permitted = if stack_rebase {
        viewer.get("stackRebase") == Some(&json!(true))
    } else {
        viewer
            .get("actions")
            .and_then(Value::as_array)
            .is_some_and(|actions| actions.iter().any(|a| a == action))
    };
    if !permitted {
        return Err(operation_error(operation, access_refusal(action)));
    }
    if let Some(method) = payload["updateMethod"].as_str()
        && !stack_rebase
        && !viewer
            .get("updateMethods")
            .and_then(Value::as_array)
            .is_some_and(|methods| methods.iter().any(|m| m == method))
    {
        return Err(operation_error(operation, access_refusal("update-branch")));
    }
    let expected = pinned_head(
        &settings,
        project,
        number,
        payload["expectedHeadSha"].as_str(),
        operation,
    )
    .await?;
    if stack {
        let ran = super::pr_stack_actions::run(&settings, project, number, payload).await;
        super::pull_requests::refresh_project_state(false);
        return ran
            .map(|_| None)
            .map_err(|e| github_failure(operation, "runAction", &e));
    }
    if action == "approve-workflows" {
        return super::pr_workflows::approve(&settings, project, number)
            .await
            .map(|()| None)
            .map_err(|e| github_failure(operation, "runAction", &e));
    }
    let remove_credits = matches!(action, "merge" | "enable-auto-merge")
        && settings.as_object().is_some_and(|settings| {
            project_setting(settings, &project.project_id, "removeAgentCreditsOnMerge")
                == Some(json!(true))
        });
    let observed_at = crate::time::now_ms();
    let summary = run(
        &settings,
        project,
        number,
        payload,
        expected.as_deref(),
        remove_credits,
    )
    .await
    .map_err(|e| github_failure(operation, "runAction", &e))?;
    Ok(summary.map(|raw| to_summary(project, &raw, observed_at)))
}

/// `runActionAndInvalidate`: readers refresh whether the action ran or was refused.
pub async fn dispatch(
    state: &SharedState,
    reference: &Ref,
    payload: &Value,
) -> Result<Value, Value> {
    let project = github_project(state, reference).await?;
    let result = run_action(state, &project, reference, payload).await;
    super::pull_requests::refresh_after_mutation(state, payload).await;
    let summary = result?;
    // A merge can merely enqueue the pull request. Reading a merged one here moves its links, and
    // with them the threads it settles, without waiting for the next sync.
    if payload["action"] == "merge" {
        let mut merged = summary.clone().filter(|s| s["state"] == "merged");
        if merged.as_ref().is_none_or(|s| s["mergedAt"].is_null()) {
            let options = super::pr_reads::SummaryOptions {
                bypass_cache: true,
                ..Default::default()
            };
            let read = super::pr_reads::summary_with(state, reference, options).await;
            merged = read.ok().filter(|s| s["state"] == "merged").or(merged);
        }
        if let Some(merged) = merged {
            crate::orchestration::settlement::sweep_after_merge(Merge {
                project_id: reference.project_id.clone(),
                repository: reference.repository.clone(),
                number: reference.number,
                merged_at: merged["mergedAt"].as_str().map_or_else(
                    || crate::time::format_iso(crate::time::now_ms()),
                    str::to_owned,
                ),
            });
        }
    }
    Ok(if payload["replyWithSummary"] == json!(true) {
        summary.unwrap_or(Value::Null)
    } else {
        Value::Null
    })
}
